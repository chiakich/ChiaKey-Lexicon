use crate::config::{Config, BONEYARD_SOURCE_ID};
use crate::files::count_lines;
use crate::importers::{dedupe_records, format_weight};
use crate::prepopulated::ServiceData;
use crate::types::{
    BigramRecord, ImportResult, KeyValueRecord, SourceRecord, VariantDemotionRecord,
};
use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::Path;

pub fn apply_records(
    conn: &mut Connection,
    records: Vec<SourceRecord>,
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    skipped: usize,
    replace_phrases: bool,
) -> Result<ImportResult> {
    let records = dedupe_records(records);
    let tx = conn.transaction()?;

    if replace_phrases && !records.is_empty() {
        tx.execute(
            "CREATE TEMP TABLE chiaki_import_replace_phrases (phrase TEXT PRIMARY KEY)",
            [],
        )?;
        {
            let mut insert =
                tx.prepare("INSERT OR IGNORE INTO chiaki_import_replace_phrases VALUES(?1)")?;
            let mut phrases = records
                .iter()
                .map(|record| record.phrase.clone())
                .collect::<Vec<_>>();
            phrases.sort();
            phrases.dedup();
            for phrase in phrases {
                insert.execute(params![phrase])?;
            }
        }
        tx.execute(
            "DELETE FROM unigrams WHERE current IN (SELECT phrase FROM chiaki_import_replace_phrases)",
            [],
        )?;
        tx.execute(
            "DELETE FROM 'Mandarin-bpmf-cin'
             WHERE value IN (SELECT phrase FROM chiaki_import_replace_phrases)
               AND key NOT LIKE '__property_%'",
            [],
        )?;
    }

    {
        let mut delete = tx.prepare("DELETE FROM unigrams WHERE qstring = ?1 AND current = ?2")?;
        let mut insert_unigram = tx.prepare("INSERT INTO unigrams VALUES(?1, ?2, ?3, 0.0)")?;
        let mut insert_cin = tx.prepare(
            "INSERT INTO 'Mandarin-bpmf-cin'
             SELECT ?1, ?2
             WHERE NOT EXISTS (
               SELECT 1 FROM 'Mandarin-bpmf-cin' WHERE key = ?1 AND value = ?2
             )",
        )?;
        for record in &records {
            delete.execute(params![record.qstring, record.phrase])?;
            insert_unigram.execute(params![record.qstring, record.phrase, record.weight])?;
            insert_cin.execute(params![record.qstring, record.phrase])?;
        }
    }

    if replace_phrases {
        tx.execute("DROP TABLE IF EXISTS chiaki_import_replace_phrases", [])?;
    }
    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            records.len() as i64,
            skipped as i64
        ],
    )?;
    tx.commit()?;

    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added: records.len(),
        skipped,
        records,
    })
}

pub fn refresh_metadata_counts(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM chiaki_db_metadata
         WHERE key IN (
             'unigram_count',
             'candidate_count',
             'associated_phrase_head_count',
             'associated_phrase_tail_count',
             'bopomofo_correction_count'
         )",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata VALUES('unigram_count', (SELECT COUNT(*) FROM unigrams))",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata VALUES('candidate_count', (SELECT COUNT(*) FROM 'Mandarin-bpmf-cin' WHERE key NOT LIKE '__property_%'))",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata
         VALUES('associated_phrase_head_count', (SELECT COUNT(*) FROM associated_phrases))",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata
         VALUES(
             'associated_phrase_tail_count',
             (
                 SELECT COALESCE(SUM(1 + LENGTH(data) - LENGTH(REPLACE(data, ',', ''))), 0)
                 FROM associated_phrases
                 WHERE data <> ''
             )
         )",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata
         VALUES(
             'bopomofo_correction_count',
             (SELECT COUNT(*) FROM 'BopomofoCorrection-bopomofo-correction-cin')
         )",
        [],
    )?;
    Ok(())
}

pub fn reorder_mandarin_bpmf_candidates(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "CREATE TEMP TABLE chiaki_mandarin_bpmf_preserved AS
         SELECT rowid AS original_rowid, key, value
         FROM 'Mandarin-bpmf-cin'
         WHERE key LIKE '__property_%'
            OR NOT EXISTS (
                SELECT 1
                FROM unigrams
                WHERE qstring = 'Mandarin-bpmf-cin'.key
                  AND current = 'Mandarin-bpmf-cin'.value
            )",
        [],
    )?;
    tx.execute("DELETE FROM 'Mandarin-bpmf-cin'", [])?;
    tx.execute(
        "INSERT INTO 'Mandarin-bpmf-cin' (key, value)
         SELECT key, value
         FROM chiaki_mandarin_bpmf_preserved
         WHERE key LIKE '__property_%'
         ORDER BY original_rowid",
        [],
    )?;
    tx.execute(
        "INSERT INTO 'Mandarin-bpmf-cin' (key, value)
         SELECT qstring, current
         FROM unigrams
         WHERE current <> ''
         ORDER BY qstring, probability DESC, current",
        [],
    )?;
    tx.execute(
        "INSERT INTO 'Mandarin-bpmf-cin' (key, value)
         SELECT key, value
         FROM chiaki_mandarin_bpmf_preserved
         WHERE key NOT LIKE '__property_%'
         ORDER BY key, original_rowid",
        [],
    )?;
    tx.execute("DROP TABLE chiaki_mandarin_bpmf_preserved", [])?;
    tx.commit()?;
    Ok(())
}

/// Give tied candidates a defined order.
///
/// The walker sorts a reading's candidates with `stable_sort`
/// (`LanguageModel::findUnigrams`), so equal weights keep the order SQLite
/// hands back, which is the physical row order. 12,003 of the 68,684 adjacent
/// candidate pairs in the lexicon are exactly tied, so for those the winner is
/// whatever the build happened to write first -- and any UPDATE reshuffles it.
/// Two databases with identical contents differed by 1.02 points of top-1
/// sentence accuracy on the spoken gold set purely from row order.
///
/// Rewriting the table in a stated order fixes the winner to the more frequent
/// word instead. Weights are untouched; only ties are affected, because
/// `probability DESC` still comes first. `current` last keeps the result
/// reproducible when neither word has a frequency.
pub fn reorder_unigrams(conn: &mut Connection, frequency: &[(String, f64)]) -> Result<usize> {
    let tx = conn.transaction()?;
    tx.execute(
        "CREATE TEMP TABLE chiaki_word_frequency (word TEXT PRIMARY KEY, per_million REAL)",
        [],
    )?;
    {
        let mut insert =
            tx.prepare("INSERT OR REPLACE INTO chiaki_word_frequency VALUES(?1, ?2)")?;
        for (word, per_million) in frequency {
            insert.execute(params![word, per_million])?;
        }
    }
    tx.execute(
        "CREATE TEMP TABLE chiaki_unigrams_ordered AS
         SELECT unigrams.qstring, unigrams.current, unigrams.probability, unigrams.backoff
         FROM unigrams
         LEFT JOIN chiaki_word_frequency ON chiaki_word_frequency.word = unigrams.current
         ORDER BY unigrams.qstring,
                  unigrams.probability DESC,
                  COALESCE(chiaki_word_frequency.per_million, 0) DESC,
                  unigrams.current",
        [],
    )?;
    tx.execute("DELETE FROM unigrams", [])?;
    let reordered = tx.execute(
        "INSERT INTO unigrams (qstring, current, probability, backoff)
         SELECT qstring, current, probability, backoff
         FROM chiaki_unigrams_ordered",
        [],
    )?;
    tx.execute("DROP TABLE chiaki_unigrams_ordered", [])?;
    tx.execute("DROP TABLE chiaki_word_frequency", [])?;
    tx.commit()?;

    Ok(reordered)
}

pub fn apply_prepopulated_service_data(
    conn: &mut Connection,
    data: &ServiceData,
    source_rows: &[(String, String, String)],
) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS prepopulated_service_data (key, value)",
        [],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS prepopulated_service_data_index
         ON prepopulated_service_data (key)",
        [],
    )?;

    let timestamp = data.timestamp.to_string();
    let rows = [
        ("canned_messages", data.canned_messages.as_str()),
        ("canned_messages_timestamp", timestamp.as_str()),
    ];

    {
        let mut delete = tx.prepare("DELETE FROM prepopulated_service_data WHERE key = ?1")?;
        let mut insert = tx.prepare("INSERT INTO prepopulated_service_data VALUES(?1, ?2)")?;
        for (key, value) in rows {
            delete.execute(params![key])?;
            insert.execute(params![key, value])?;
        }
    }
    tx.execute(
        "DELETE FROM prepopulated_service_data
         WHERE key IN ('onekey_services', 'onekey_services_timestamp')",
        [],
    )?;

    {
        let mut delete = tx.prepare("DELETE FROM chiaki_db_sources WHERE source = ?1")?;
        let mut insert =
            tx.prepare("INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)")?;
        for (source, kind, sha256) in source_rows {
            delete.execute(params![source])?;
            insert.execute(params![source, kind, sha256, 1_i64, 2_i64, 0_i64])?;
        }
    }

    tx.commit()?;
    Ok(())
}

pub fn apply_key_value_records(
    conn: &mut Connection,
    table_name: &str,
    records: &[KeyValueRecord],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    skipped: usize,
    indexes: &[(&str, &str)],
) -> Result<ImportResult> {
    let table = quote_identifier(table_name);
    let tx = conn.transaction()?;

    tx.execute(&format!("DROP TABLE IF EXISTS {table}"), [])?;
    tx.execute(&format!("CREATE TABLE {table} (key, value)"), [])?;

    {
        let mut insert = tx.prepare(&format!("INSERT INTO {table} VALUES(?1, ?2)"))?;
        for record in records {
            insert.execute(params![record.key, record.value])?;
        }
    }

    for (index_name, column) in indexes {
        tx.execute(
            &format!(
                "CREATE INDEX {} ON {table} ({})",
                quote_identifier(index_name),
                quote_identifier(column)
            ),
            [],
        )?;
    }

    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            records.len() as i64,
            skipped as i64
        ],
    )?;

    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added: records.len(),
        skipped,
        records: Vec::new(),
    })
}

pub fn apply_associated_phrase_records(
    conn: &mut Connection,
    records: &[KeyValueRecord],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    added: usize,
    skipped: usize,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;

    tx.execute("DROP INDEX IF EXISTS associated_phrases_index", [])?;
    tx.execute("DROP TABLE IF EXISTS associated_phrases", [])?;
    tx.execute("CREATE TABLE associated_phrases (headchar, data)", [])?;

    {
        let mut insert = tx.prepare("INSERT INTO associated_phrases VALUES(?1, ?2)")?;
        for record in records {
            insert.execute(params![record.key, record.value])?;
        }
    }

    tx.execute(
        "CREATE INDEX associated_phrases_index ON associated_phrases (headchar)",
        [],
    )?;
    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            added as i64,
            skipped as i64
        ],
    )?;

    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added,
        skipped,
        records: Vec::new(),
    })
}

pub fn load_bigram_readings(
    conn: &Connection,
) -> Result<(
    HashMap<String, Vec<String>>,
    HashMap<String, HashSet<String>>,
)> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT qstring, current FROM unigrams
         WHERE probability < 0 AND current <> ''
           AND qstring NOT LIKE '\\_punctuation%' ESCAPE '\\'
           AND qstring NOT LIKE '\\_ctrl%' ESCAPE '\\'",
    )?;
    let mut by_word: HashMap<String, Vec<String>> = HashMap::new();
    let mut by_reading: HashMap<String, HashSet<String>> = HashMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let qstring: String = row.get(0)?;
        let current: String = row.get(1)?;
        by_word
            .entry(current.clone())
            .or_default()
            .push(qstring.clone());
        by_reading.entry(qstring).or_default().insert(current);
    }
    for qstrings in by_word.values_mut() {
        qstrings.sort();
    }
    Ok((by_word, by_reading))
}

pub fn load_bigram_scores(conn: &Connection) -> Result<HashMap<(String, String, String), f64>> {
    let mut stmt = conn.prepare(
        "SELECT qstring, previous, current, MAX(probability) FROM bigrams
         GROUP BY qstring, previous, current",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ),
            row.get::<_, f64>(3)?,
        ))
    })?;
    rows.collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(Into::into)
}

pub fn apply_pmi_bigrams(
    conn: &mut Connection,
    raised: &[BigramRecord],
    added: &[BigramRecord],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    skipped: usize,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;
    {
        let mut raise = tx.prepare(
            "UPDATE bigrams SET probability = ?4
             WHERE qstring = ?1 AND previous = ?2 AND current = ?3 AND probability < ?4",
        )?;
        for record in raised {
            raise.execute(params![
                record.qstring,
                record.previous,
                record.current,
                record.probability
            ])?;
        }
        let mut insert = tx.prepare("INSERT INTO bigrams VALUES(?1, ?2, ?3, ?4)")?;
        for record in added {
            insert.execute(params![
                record.qstring,
                record.previous,
                record.current,
                record.probability
            ])?;
        }
    }
    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            (raised.len() + added.len()) as i64,
            skipped as i64
        ],
    )?;
    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added: raised.len() + added.len(),
        skipped,
        records: Vec::new(),
    })
}

pub fn delete_bigrams_containing(
    conn: &mut Connection,
    characters: &[char],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;
    let seen: i64 = tx.query_row("SELECT COUNT(*) FROM bigrams", [], |row| row.get(0))?;
    let mut removed = 0;
    {
        let mut delete = tx.prepare(
            "DELETE FROM bigrams WHERE instr(previous, ?1) > 0 OR instr(current, ?1) > 0",
        )?;
        for character in characters {
            removed += delete.execute(params![character.to_string()])?;
        }
    }
    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![source_path, kind, source_sha256, seen, removed as i64, 0],
    )?;
    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen: seen as usize,
        added: removed,
        skipped: 0,
        records: Vec::new(),
    })
}

pub fn single_characters_at_reading(conn: &Connection, qstring: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT current FROM unigrams WHERE qstring = ?1 AND length(current) = 1
         ORDER BY current",
    )?;
    let characters = statement
        .query_map(params![qstring], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(characters)
}

pub fn delete_bigram_tokens_at_reading(
    conn: &mut Connection,
    tokens: &[(String, String)],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;
    let seen: i64 = tx.query_row("SELECT COUNT(*) FROM bigrams", [], |row| row.get(0))?;
    let mut removed = 0;
    {
        let mut delete = tx.prepare(
            "DELETE FROM bigrams
             WHERE (current = ?2 AND substr(qstring, -length(?1)-1) = ' ' || ?1)
                OR (previous = ?2 AND substr(qstring, 1, length(?1)+1) = ?1 || ' ')",
        )?;
        for (qstring, phrase) in tokens {
            removed += delete.execute(params![qstring, phrase])?;
        }
    }
    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![source_path, kind, source_sha256, seen, removed as i64, 0],
    )?;
    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen: seen as usize,
        added: removed,
        skipped: 0,
        records: Vec::new(),
    })
}

pub fn fold_variant_bigrams(
    conn: &mut Connection,
    preferred_by_variant: &HashMap<String, String>,
    source_path: &str,
    kind: &str,
    source_sha256: &str,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;
    let seen: i64 = tx.query_row("SELECT COUNT(*) FROM bigrams", [], |row| row.get(0))?;
    // Only fold where both forms share the reading, so qstring stays valid.
    let mut shared_readings: Vec<(String, String, String)> = Vec::new();
    {
        let mut readings = tx.prepare(
            "SELECT DISTINCT v.qstring FROM unigrams v JOIN unigrams p ON p.qstring = v.qstring
             WHERE v.current = ?1 AND p.current = ?2",
        )?;
        let mut variants = preferred_by_variant.iter().collect::<Vec<_>>();
        variants.sort();
        for (variant, preferred) in variants {
            for qstring in
                readings.query_map(params![variant, preferred], |row| row.get::<_, String>(0))?
            {
                shared_readings.push((qstring?, variant.clone(), preferred.clone()));
            }
        }
    }
    let mut folded = 0;
    {
        let mut move_current = tx.prepare(
            "UPDATE bigrams SET current = ?3
             WHERE current = ?2 AND substr(qstring, -length(?1)-1) = ' ' || ?1",
        )?;
        let mut move_previous = tx.prepare(
            "UPDATE bigrams SET previous = ?3
             WHERE previous = ?2 AND substr(qstring, 1, length(?1)+1) = ?1 || ' '",
        )?;
        let mut dedupe = tx.prepare(
            "DELETE FROM bigrams
             WHERE (current = ?1 OR previous = ?1) AND EXISTS (
                 SELECT 1 FROM bigrams other
                 WHERE other.qstring = bigrams.qstring
                   AND other.previous = bigrams.previous
                   AND other.current = bigrams.current
                   AND (other.probability > bigrams.probability
                        OR (other.probability = bigrams.probability
                            AND other.rowid < bigrams.rowid)))",
        )?;
        for (qstring, variant, preferred) in &shared_readings {
            folded += move_current.execute(params![qstring, variant, preferred])?;
            folded += move_previous.execute(params![qstring, variant, preferred])?;
            dedupe.execute(params![preferred])?;
        }
    }
    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![source_path, kind, source_sha256, seen, folded as i64, 0],
    )?;
    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen: seen as usize,
        added: folded,
        skipped: 0,
        records: Vec::new(),
    })
}

pub fn apply_bigram_records(
    conn: &mut Connection,
    records: &[BigramRecord],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    skipped: usize,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;

    tx.execute(
        "CREATE TABLE IF NOT EXISTS bigrams (qstring, previous, current, probability)",
        [],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS bigrams_index ON bigrams (qstring)",
        [],
    )?;

    {
        let mut delete = tx.prepare(
            "DELETE FROM bigrams
             WHERE qstring = ?1 AND previous = ?2 AND current = ?3",
        )?;
        let mut insert = tx.prepare("INSERT INTO bigrams VALUES(?1, ?2, ?3, ?4)")?;
        for record in records {
            delete.execute(params![record.qstring, record.previous, record.current])?;
            insert.execute(params![
                record.qstring,
                record.previous,
                record.current,
                record.probability
            ])?;
        }
    }

    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            records.len() as i64,
            skipped as i64
        ],
    )?;

    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added: records.len(),
        skipped,
        records: Vec::new(),
    })
}

pub fn apply_variant_demotions(
    conn: &mut Connection,
    records: &[VariantDemotionRecord],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    skipped: usize,
    source_id: &'static str,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;
    let mut affected = Vec::new();

    for record in records {
        {
            let mut stmt = tx.prepare(
                "SELECT qstring, current
                 FROM unigrams
                 WHERE current = ?1 AND probability > ?2",
            )?;
            let rows = stmt.query_map(params![record.phrase, record.max_weight], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (qstring, phrase) = row?;
                affected.push(SourceRecord {
                    qstring,
                    phrase,
                    weight: record.max_weight,
                    source_id,
                    tags: record.tags.clone(),
                });
            }
        }
        tx.execute(
            "UPDATE unigrams
             SET probability = ?2
             WHERE current = ?1 AND probability > ?2",
            params![record.phrase, record.max_weight],
        )?;
    }

    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            affected.len() as i64,
            skipped as i64
        ],
    )?;

    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added: affected.len(),
        skipped,
        records: affected,
    })
}

pub fn load_unigram_rows(conn: &Connection) -> Result<Vec<(String, String, f64)>> {
    let mut stmt = conn.prepare("SELECT qstring, current, probability FROM unigrams")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub fn apply_qstring_variant_demotions(
    conn: &mut Connection,
    records: &[SourceRecord],
    source_path: &str,
    kind: &str,
    source_sha256: &str,
    seen: usize,
    skipped: usize,
) -> Result<ImportResult> {
    let tx = conn.transaction()?;
    let mut affected = Vec::new();

    for record in records {
        {
            let mut stmt = tx.prepare(
                "SELECT qstring, current
                 FROM unigrams
                 WHERE qstring = ?1 AND current = ?2 AND probability > ?3",
            )?;
            let rows = stmt.query_map(
                params![record.qstring, record.phrase, record.weight],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            for row in rows {
                let (qstring, phrase) = row?;
                affected.push(SourceRecord {
                    qstring,
                    phrase,
                    weight: record.weight,
                    source_id: record.source_id,
                    tags: record.tags.clone(),
                });
            }
        }
        tx.execute(
            "UPDATE unigrams
             SET probability = ?3
             WHERE qstring = ?1 AND current = ?2 AND probability > ?3",
            params![record.qstring, record.phrase, record.weight],
        )?;
    }

    tx.execute(
        "DELETE FROM chiaki_db_sources WHERE source = ?1",
        params![source_path],
    )?;
    tx.execute(
        "INSERT INTO chiaki_db_sources VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            source_path,
            kind,
            source_sha256,
            seen as i64,
            affected.len() as i64,
            skipped as i64
        ],
    )?;

    tx.commit()?;
    Ok(ImportResult {
        source_path: source_path.to_string(),
        seen,
        added: affected.len(),
        skipped,
        records: affected,
    })
}

pub fn update_release_metadata_rows(conn: &Connection, cfg: &Config) -> Result<()> {
    conn.execute("DELETE FROM cooked_information WHERE key = 'version'", [])?;
    conn.execute(
        "INSERT INTO cooked_information VALUES('version', ?1)",
        params![cfg.language_model_version],
    )?;
    conn.execute(
        "DELETE FROM chiaki_db_metadata WHERE key IN ('version', 'lexicon_release_version', 'lexicon_release_generator', 'generated_at')",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata VALUES('version', ?1)",
        params![cfg.language_model_version],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata VALUES('lexicon_release_version', ?1)",
        params![cfg.release_version],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata VALUES('lexicon_release_generator', 'cargo run --release -- prepare-release')",
        [],
    )?;
    conn.execute(
        "INSERT INTO chiaki_db_metadata VALUES('generated_at', ?1)",
        params![cfg.generated_at],
    )?;
    Ok(())
}

pub fn write_normalized(
    conn: &Connection,
    path: &Path,
    source_keys: &HashMap<(String, String), SourceRecord>,
) -> Result<()> {
    let mut file = File::create(path)?;
    let mut stmt = conn.prepare(
        "SELECT qstring AS reading, current AS phrase, probability AS weight
         FROM unigrams
         WHERE current <> ''
         ORDER BY qstring, current",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    for row in rows {
        let (reading, phrase, weight) = row?;
        if phrase.contains('\t') || phrase.contains('\n') {
            continue;
        }
        let key = (reading.clone(), phrase.clone());
        let (source_id, tags) = match source_keys.get(&key) {
            Some(record) => (record.source_id, record.tags.as_str()),
            None => (BONEYARD_SOURCE_ID, "unigram,keykey-boneyard"),
        };
        writeln!(
            file,
            "{}\t{}\t{}\t{}\t{}",
            reading,
            phrase,
            format_weight(weight),
            source_id,
            tags
        )?;
    }
    Ok(())
}

pub fn db_metadata(conn: &Connection) -> Result<BTreeMap<String, Value>> {
    let mut stmt = conn.prepare("SELECT key, value FROM chiaki_db_metadata ORDER BY key")?;
    let rows = stmt.query_map([], |row| {
        let key = row.get::<_, String>(0)?;
        let value = match row.get_ref(1)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => json!(value),
            ValueRef::Real(value) => json!(value),
            ValueRef::Text(value) => json!(String::from_utf8_lossy(value).to_string()),
            ValueRef::Blob(value) => json!(hex_string(value)),
        };
        Ok((key, value))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (key, value) = row?;
        map.insert(key, value);
    }
    Ok(map)
}

pub fn db_source_rows(conn: &Connection) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT source, kind, sha256, seen, added, skipped FROM chiaki_db_sources ORDER BY source",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(json!({
            "source": row.get::<_, String>(0)?,
            "kind": row.get::<_, String>(1)?,
            "sha256": row.get::<_, String>(2)?,
            "seen": row.get::<_, i64>(3)?,
            "added": row.get::<_, i64>(4)?,
            "skipped": row.get::<_, i64>(5)?
        }))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub fn stats_for_source_rows(source_rows: &[Value], prefix_or_path: &str) -> Vec<Value> {
    source_rows
        .iter()
        .filter(|row| {
            row.get("source")
                .and_then(Value::as_str)
                .is_some_and(|source| {
                    source == prefix_or_path || source.starts_with(prefix_or_path)
                })
        })
        .cloned()
        .collect()
}

pub fn db_counts(
    conn: &Connection,
    normalized_path: &Path,
    metadata: &BTreeMap<String, Value>,
) -> Result<Value> {
    let unigrams: i64 = conn.query_row("SELECT COUNT(*) FROM unigrams", [], |row| row.get(0))?;
    let bigrams: i64 = conn.query_row("SELECT COUNT(*) FROM bigrams", [], |row| row.get(0))?;
    let mandarin_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM 'Mandarin-bpmf-cin'", [], |row| {
            row.get(0)
        })?;
    let associated_phrase_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM associated_phrases", [], |row| {
            row.get(0)
        })?;
    let bopomofo_correction_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM 'BopomofoCorrection-bopomofo-correction-cin'",
        [],
        |row| row.get(0),
    )?;
    let normalized_rows = count_lines(normalized_path)? as i64;
    let candidate_rows = metadata
        .get("candidate_count")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str()?.parse::<i64>().ok())
        })
        .unwrap_or_default();
    let associated_phrase_tails = metadata
        .get("associated_phrase_tail_count")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str()?.parse::<i64>().ok())
        })
        .unwrap_or_default();
    Ok(json!({
        "unigrams": unigrams,
        "bigrams": bigrams,
        "candidate_rows": candidate_rows,
        "mandarin_bpmf_cin_rows": mandarin_rows,
        "bopomofo_correction_rows": bopomofo_correction_rows,
        "associated_phrase_rows": associated_phrase_rows,
        "associated_phrase_tails": associated_phrase_tails,
        "normalized_rows": normalized_rows
    }))
}

fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub fn load_existing_exact_keys(conn: &Connection) -> Result<HashSet<(String, String)>> {
    let mut stmt = conn.prepare("SELECT qstring, current FROM unigrams WHERE current <> ''")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.collect::<std::result::Result<HashSet<_>, _>>()
        .map_err(Into::into)
}

pub fn load_existing_phrases(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT DISTINCT current FROM unigrams WHERE current <> ''")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect::<std::result::Result<HashSet<_>, _>>()
        .map_err(Into::into)
}

pub fn load_existing_phrase_weights(conn: &Connection) -> Result<Vec<(String, String, f64)>> {
    let mut stmt = conn.prepare(
        "SELECT qstring, current, probability
         FROM unigrams
         WHERE current <> ''",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub fn load_best_qstring_weights(conn: &Connection) -> Result<HashMap<String, f64>> {
    let mut stmt = conn.prepare(
        "SELECT qstring, MAX(probability)
         FROM unigrams
         WHERE current <> ''
         GROUP BY qstring",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
    })?;
    rows.collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(Into::into)
}

// Best unigram probability keyed by the word itself (current), for calibrating
// bigram log-probs relative to the unigram floor the walker compares against.
pub fn load_best_unigram_weights_by_current(conn: &Connection) -> Result<HashMap<String, f64>> {
    let mut stmt = conn.prepare(
        "SELECT current, MAX(probability)
         FROM unigrams
         WHERE current <> ''
         GROUP BY current",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
    })?;
    rows.collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(Into::into)
}

// Bigram calibration anchors a row to the unigram the walker compares it against,
// which lives at the row's own reading — not at the phrase's best reading. Keying
// by text alone would anchor every reading of a polyphonic `current` to its
// strongest one and over-boost the rest.
pub fn load_best_unigram_weights_by_current_and_qstring(
    conn: &Connection,
) -> Result<HashMap<(String, String), f64>> {
    let mut stmt = conn.prepare(
        "SELECT current, qstring, MAX(probability)
         FROM unigrams
         WHERE current <> ''
         GROUP BY current, qstring",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
            row.get::<_, f64>(2)?,
        ))
    })?;
    rows.collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(Into::into)
}

pub fn load_character_phrase_evidence(
    conn: &Connection,
    min_phrase_weight: f64,
) -> Result<Vec<(String, String, f64, f64, usize)>> {
    let mut stmt = conn.prepare(
        "SELECT c.qstring,
                c.current,
                c.probability,
                MAX(p.probability),
                COUNT(*)
         FROM unigrams c
         JOIN unigrams p
           ON length(c.current) = 1
          AND length(p.current) > 1
          AND length(p.qstring) = length(p.current) * 2
          AND substr(p.current, 1, 1) = c.current
          AND substr(p.qstring, 1, 2) = c.qstring
         WHERE p.probability >= ?1
         GROUP BY c.qstring, c.current, c.probability",
    )?;
    let rows = stmt.query_map(params![min_phrase_weight], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
            row.get::<_, f64>(3)?,
            row.get::<_, i64>(4)? as usize,
        ))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub fn load_primary_character_readings(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare(
        "SELECT qstring, current, probability
         FROM unigrams
         WHERE current <> ''
         ORDER BY current, probability DESC, qstring",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut readings = HashMap::new();
    for row in rows {
        let (qstring, phrase) = row?;
        if phrase.chars().count() == 1
            && !(qstring.starts_with("_punctuation_") || qstring.starts_with("_ctrl_"))
        {
            readings.entry(phrase).or_insert(qstring);
        }
    }
    Ok(readings)
}

#[cfg(test)]
mod tests {
    use super::{
        delete_bigram_tokens_at_reading, delete_bigrams_containing, fold_variant_bigrams,
        single_characters_at_reading,
    };
    use rusqlite::{params, Connection};
    use std::collections::HashMap;

    fn conn_with(unigrams: &[(&str, &str)], bigrams: &[(&str, &str, &str, f64)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE unigrams (qstring TEXT, current TEXT, probability REAL, backoff REAL);
             CREATE TABLE bigrams (qstring TEXT, previous TEXT, current TEXT, probability REAL);
             CREATE TABLE chiaki_db_sources (source TEXT, kind TEXT, sha256 TEXT, seen INTEGER, added INTEGER, skipped INTEGER);",
        )
        .unwrap();
        for (code, phrase) in unigrams {
            conn.execute(
                "INSERT INTO unigrams VALUES(?1, ?2, -1, 0)",
                params![code, phrase],
            )
            .unwrap();
        }
        for (code, previous, current, probability) in bigrams {
            conn.execute(
                "INSERT INTO bigrams VALUES(?1, ?2, ?3, ?4)",
                params![code, previous, current, probability],
            )
            .unwrap();
        }
        conn
    }

    fn bigram_rows(conn: &Connection) -> Vec<(String, String, String, f64)> {
        let mut statement = conn
            .prepare("SELECT qstring, previous, current, probability FROM bigrams ORDER BY 1, 2, 3")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn folds_variant_bigrams_onto_preferred_form_keeping_the_best_score() {
        let mut conn = conn_with(
            &[("L`89", "下週"), ("L`89", "下周"), ("FW", "表")],
            &[
                ("ab L`89", "預計", "下周", -0.05),
                ("ab L`89", "預計", "下週", -0.5),
                ("L`89 cd", "下周", "會", -0.3),
                // Different reading than the shared one: left alone.
                ("ab xx", "預計", "下周", -0.2),
            ],
        );
        let preferred = HashMap::from([("下周".to_string(), "下週".to_string())]);

        let result = fold_variant_bigrams(&mut conn, &preferred, "test", "fold", "sha").unwrap();

        assert_eq!(result.added, 2);
        assert_eq!(
            bigram_rows(&conn),
            vec![
                ("L`89 cd".into(), "下週".into(), "會".into(), -0.3),
                ("ab L`89".into(), "預計".into(), "下週".into(), -0.05),
                ("ab xx".into(), "預計".into(), "下周".into(), -0.2),
            ]
        );
    }

    #[test]
    fn drops_de_tone_tokens_only_at_the_policy_reading() {
        let mut conn = conn_with(
            &[],
            &[
                ("ab nq", "模型", "地", -0.3),
                ("ab :_", "慢慢", "地", -0.3),
                ("nq cd", "地", "回答", -0.3),
                ("ab nq", "模型", "的", -0.3),
            ],
        );
        let tokens = vec![("nq".to_string(), "地".to_string())];

        let result =
            delete_bigram_tokens_at_reading(&mut conn, &tokens, "test", "drop", "sha").unwrap();

        assert_eq!(result.added, 2);
        assert_eq!(
            bigram_rows(&conn),
            vec![
                ("ab :_".into(), "慢慢".into(), "地".into(), -0.3),
                ("ab nq".into(), "模型".into(), "的".into(), -0.3),
            ]
        );
    }

    #[test]
    fn drops_bigrams_containing_pronoun_variants_on_either_side() {
        let mut conn = conn_with(
            &[],
            &[
                ("a b", "妳", "以為", -0.05),
                ("a b", "發現", "她們", -0.3),
                ("a b", "你", "以為", -0.3),
            ],
        );

        let result =
            delete_bigrams_containing(&mut conn, &['她', '妳'], "test", "drop", "sha").unwrap();

        assert_eq!(result.added, 2);
        assert_eq!(
            bigram_rows(&conn),
            vec![("a b".into(), "你".into(), "以為".into(), -0.3)]
        );
    }

    #[test]
    fn lists_only_single_characters_at_a_reading() {
        let conn = conn_with(
            &[("0_", "視"), ("0_", "是"), ("0_", "是非"), ("cf", "到")],
            &[],
        );

        assert_eq!(
            single_characters_at_reading(&conn, "0_").unwrap(),
            vec!["是".to_string(), "視".to_string()]
        );
    }
}
