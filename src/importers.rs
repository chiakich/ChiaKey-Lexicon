use crate::config::{
    Config, AGAIN_PHRASE_SOURCE_ID, CHIAKEY_AUTO_HOTWORDS_SOURCE_ID, CHIAKI_WEB_OVERLAY_SOURCE_ID,
    GENERATED_CHARACTER_EVIDENCE_SOURCE_ID, LIBCHEWING_SOURCE_ID, OPENCC_VARIANT_SOURCE_ID,
    OVERLAY_SOURCE_ID, PERSON_PRONOUN_VARIANT_SOURCE_ID, RIME_ESSAY_SOURCE_ID,
    VARIANT_PREFERENCE_SOURCE_ID,
};
use crate::opencc;
use crate::phonetics::{phrase_candidate, qstring_for_bpmf_sequence};
use crate::types::{
    BigramRecord, ConversionRule, LibchewingFile, LibchewingWeightMode, SourceRecord,
    VariantDemotionRecord,
};
use anyhow::{bail, Context, Result};
use csv::StringRecord;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const LIBCHEWING_PHRASE_SEGMENT_BONUS: f64 = 0.5;
const LIBCHEWING_PHRASE_SEGMENT_BONUS_THRESHOLD: f64 = -0.75;
const LIBCHEWING_PHRASE_SEGMENT_BONUS_FULL_AT: f64 = -1.5;
pub const LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_MIN_PHRASE_WEIGHT: f64 = -1.0;
const LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_MIN_SUPPORT: usize = 3;
const LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_CURRENT_THRESHOLD: f64 = -2.4;
const LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_PENALTY: f64 = 1.0;
const LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_MAX_WEIGHT: f64 = -1.35;
pub const POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_MIN_PHRASE_WEIGHT: f64 = -1.35;
const POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_CURRENT_THRESHOLD: f64 = -2.4;
const POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_PENALTY: f64 = 0.5;
const POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_MAX_WEIGHT: f64 = -1.55;
const RIME_OVERLAP_RERANK_MARGIN: f64 = 0.01;
const RIME_OVERLAP_RERANK_MAX_WEIGHT: f64 = -0.5;
const RIME_OVERLAP_RERANK_MAX_BOOST: f64 = 0.35;
const RIME_OVERLAP_RERANK_STRONG_GROUP_THRESHOLD: f64 = -0.75;
// Raw rime-essay counts are noisy at this scale; require the higher-scoring
// candidate to clear this ratio over the current floor before we let it
// overtake, so near-tied counts (e.g. 599 vs 589) don't flip an order that
// libchewing's own frequency gap already established more reliably.
const RIME_OVERLAP_RERANK_MIN_SCORE_RATIO: f64 = 1.15;
const RIME_SPLIT_RERANK_MARGIN: f64 = 0.01;
const RIME_SPLIT_RERANK_MAX_EVIDENCE_BONUS: f64 = 0.03;
const RIME_SPLIT_RERANK_MAX_WEIGHT: f64 = RIME_OVERLAP_RERANK_STRONG_GROUP_THRESHOLD;
// Kept: protects phrases losing to a [phrase+char] split (e.g. 測試題 vs 測試+提), which the engine length prior can't cover.
const RIME_SPLIT_RERANK_MAX_BOOST: f64 = 0.35;
const RIME_SPLIT_RERANK_MAX_GAP: f64 = 0.75;
const RIME_EXISTING_RERANK_MAX_SPLIT_BOOST: f64 = 0.05;
const PHRASE_SPLIT_RERANK_MARGIN: f64 = 0.01;
const PHRASE_SPLIT_RERANK_MAX_GAP: f64 = 0.25;
const PHRASE_SPLIT_RERANK_CEILING: f64 = BIGRAM_PROB_CEILING;
const SINGLE_CHAR_HOMOPHONE_RERANK_MARGIN: f64 = 0.01;
const SINGLE_CHAR_HOMOPHONE_RERANK_MAX_WEIGHT_GAP: f64 = 0.25;
const SINGLE_CHAR_HOMOPHONE_RERANK_PHRASE_EVIDENCE_MIN_RATIO: f64 = 2.0;
const SINGLE_CHAR_HOMOPHONE_RERANK_PHRASE_EVIDENCE_MIN_SUPPORT: usize = 3;
const SINGLE_CHAR_HOMOPHONE_RERANK_PHRASE_EVIDENCE_MIN_WEIGHT: f64 = -1.35;
const OPENCC_VARIANT_DEMOTION_MARGIN: f64 = 0.01;
const COUNTERPART_DEMOTION_MARGIN: f64 = 0.01;
// Project policy: pronouns default to the 人-radical form.
pub const PERSON_PRONOUN_VARIANTS: [(char, char); 6] = [
    ('她', '他'),
    ('它', '他'),
    ('牠', '他'),
    ('祂', '他'),
    ('妳', '你'),
    ('祢', '你'),
];
// A reading-supplements alternate reading whose qstring is already occupied
// by a different, already-established phrase must stay strictly below that
// phrase's weight — it should be reachable by cycling, never win by default.
const READING_SUPPLEMENT_CONFLICT_MARGIN: f64 = 0.01;

#[derive(Clone, Copy)]
struct RimeScore {
    score: i64,
    converted: bool,
}

pub struct RimeNormalization<'a> {
    conversion_rules: &'a [ConversionRule],
    opencc: Option<OpenccNormalization<'a>>,
}

struct OpenccNormalization<'a> {
    binary: &'a Path,
    config: &'a Path,
}

pub struct NormalizedRimeEssay {
    entries: Vec<RimeEssayEntry>,
    seen: usize,
    skipped: usize,
}

struct RimeEssayEntry {
    phrase: String,
    score: i64,
    conversion_tags: Vec<String>,
}

impl<'a> RimeNormalization<'a> {
    #[cfg(test)]
    pub fn without_opencc(conversion_rules: &'a [ConversionRule]) -> Self {
        Self {
            conversion_rules,
            opencc: None,
        }
    }

    pub fn with_opencc(
        conversion_rules: &'a [ConversionRule],
        binary: &'a Path,
        config: &'a Path,
    ) -> Self {
        Self {
            conversion_rules,
            opencc: Some(OpenccNormalization { binary, config }),
        }
    }
}

pub fn libchewing_max_score(paths: &[PathBuf]) -> Result<i64> {
    let mut max_score = 1;
    for path in paths {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .comment(Some(b'#'))
            .from_path(path)
            .with_context(|| format!("read {}", path.display()))?;
        for row in reader.records() {
            let row = row?;
            if let Some(score) = row.get(1).and_then(parse_i64) {
                max_score = max_score.max(score);
            }
        }
    }
    Ok(max_score)
}

pub fn parse_libchewing_csv(
    entry: &LibchewingFile,
    max_score: i64,
    existing_exact_keys: Option<&HashSet<(String, String)>>,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .comment(Some(b'#'))
        .from_path(&entry.path)
        .with_context(|| format!("read {}", entry.path.display()))?;

    for row in reader.records() {
        seen += 1;
        let row = row?;
        match parse_libchewing_row(&row, entry, max_score, existing_exact_keys) {
            Some(record) => records.push(record),
            None => skipped += 1,
        }
    }

    Ok((dedupe_records(records), seen, skipped))
}

#[cfg(test)]
pub fn parse_rime_essay(
    path: &Path,
    cfg: &Config,
    char_readings: &HashMap<String, String>,
    existing_phrases: &HashSet<String>,
    existing_qstring_weights: &HashMap<String, f64>,
    normalization: &RimeNormalization<'_>,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let normalized = read_normalized_rime_essay(path, normalization)?;
    parse_normalized_rime_essay(
        &normalized,
        cfg,
        char_readings,
        existing_phrases,
        existing_qstring_weights,
    )
}

// rime-essay assigns each character its single highest-probability reading. For
// 地 that is the ˙ㄉㄜ (de) neutral tone — an artifact of 的's frequency bleeding
// into 地 in the seed lexicon — which is both phonetically wrong for place words
// (地區/地圖/地址…) and collides with 的 on the same qstring `nq`. Non-final 地 is
// essentially always the place morpheme (ㄉㄧˋ); the adverbial marker that
// legitimately reads ˙ㄉㄜ (慢慢地/認真地) only appears phrase-final, so we override
// non-final 地 to ㄉㄧˋ and leave the final position to the primary reading.
fn essay_char_reading_override(
    character: char,
    index: usize,
    syllable_count: usize,
) -> Option<&'static str> {
    const DI_PLACE_QSTRING: &str = ":_"; // ㄉㄧˋ
    let is_final = index + 1 == syllable_count;
    if character == '地' && !is_final {
        return Some(DI_PLACE_QSTRING);
    }
    None
}

pub fn parse_normalized_rime_essay(
    normalized: &NormalizedRimeEssay,
    cfg: &Config,
    char_readings: &HashMap<String, String>,
    existing_phrases: &HashSet<String>,
    existing_qstring_weights: &HashMap<String, f64>,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let mut raw_rows: Vec<(String, i64, String, usize, Vec<String>)> = Vec::new();
    let seen = normalized.seen;
    let mut skipped = normalized.skipped;
    let mut max_score = 1;

    for entry in &normalized.entries {
        let phrase = entry.phrase.clone();
        let score = entry.score;
        if score < cfg.rime_essay_min_score
            || !phrase_candidate(&phrase, 2, cfg.max_phrase_codepoints)
            || existing_phrases.contains(&phrase)
        {
            skipped += 1;
            continue;
        }

        let mut qstring = String::new();
        let mut ok = true;
        let characters = phrase.chars().collect::<Vec<_>>();
        let syllable_count = characters.len();
        for (index, character) in characters.iter().enumerate() {
            if let Some(reading) = essay_char_reading_override(*character, index, syllable_count) {
                qstring.push_str(reading);
                continue;
            }
            let key = character.to_string();
            match char_readings.get(&key) {
                Some(reading) => qstring.push_str(reading),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            skipped += 1;
            continue;
        }

        max_score = max_score.max(score);
        raw_rows.push((
            phrase,
            score,
            qstring,
            syllable_count,
            entry.conversion_tags.clone(),
        ));
    }

    let records = raw_rows
        .into_iter()
        .map(
            |(phrase, score, qstring, syllable_count, conversion_tags)| {
                let base_weight = rime_weight(score, max_score);
                let weight = rime_split_rerank_weight(
                    base_weight,
                    &qstring,
                    syllable_count,
                    existing_qstring_weights,
                );
                let split_tag = if weight > base_weight {
                    ",split-rerank"
                } else {
                    ""
                };
                let conversion_tag = if conversion_tags.is_empty() {
                    String::new()
                } else {
                    format!(",conversion-fix,{}", conversion_tags.join(","))
                };
                let tags = format!(
                    "unigram,{RIME_ESSAY_SOURCE_ID},supplemental{split_tag}{conversion_tag}"
                );
                SourceRecord {
                    qstring,
                    phrase,
                    weight,
                    source_id: RIME_ESSAY_SOURCE_ID,
                    tags,
                }
            },
        )
        .collect::<Vec<_>>();

    Ok((dedupe_records(records), seen, skipped))
}

// Single-character homophones share a reading group but libchewing's per-character
// frequency is syllable-flattened (all ㄐㄧㄣˋ chars ~17804), so the most common
// character often is not the top candidate. Re-rank within each reading group using
// rime-essay single-char frequency, promoting the essay winner to the group top when
// its frequency advantage over the current top clears min_ratio. Raise-only.
pub fn parse_single_char_homophone_reranks(
    path: &Path,
    existing_records: &[(String, String, f64)],
    min_ratio: f64,
    conversion_rules: &[ConversionRule],
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut essay_freq: HashMap<String, i64> = HashMap::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((phrase, score_text)) = line.split_once('\t') else {
            continue;
        };
        if phrase.chars().count() != 1 {
            continue;
        }
        // This path reads the raw essay, so the conversion policy has to be
        // applied here too. Without it the essay's count for a variant the
        // policy rejects reranks that variant back above the form we chose --
        // `臺` (11268 in the essay) would keep winning over `台`. Counts merge
        // into the target so the rejected variant's evidence is not lost.
        let (phrase, _) = apply_conversion_rules(phrase, conversion_rules);
        if let Some(score) = parse_i64(score_text) {
            essay_freq
                .entry(phrase)
                .and_modify(|total| *total += score)
                .or_insert(score);
        }
    }

    let mut groups: HashMap<String, HashMap<String, f64>> = HashMap::new();
    let mut phrase_evidence: HashMap<(String, String), (f64, usize)> = HashMap::new();
    for (qstring, phrase, weight) in existing_records {
        if phrase.chars().count() != 1 || qstring.chars().count() != 2 {
            if phrase.chars().count() > 1 && qstring.chars().count() == phrase.chars().count() * 2 {
                let head = phrase.chars().next().unwrap().to_string();
                let head_qstring = qstring.chars().take(2).collect::<String>();
                if *weight >= SINGLE_CHAR_HOMOPHONE_RERANK_PHRASE_EVIDENCE_MIN_WEIGHT {
                    phrase_evidence
                        .entry((head_qstring, head))
                        .and_modify(|(best_weight, support_count)| {
                            if *weight > *best_weight {
                                *best_weight = *weight;
                            }
                            *support_count += 1;
                        })
                        .or_insert((*weight, 1));
                }
            }
            continue;
        }
        groups
            .entry(qstring.clone())
            .or_default()
            .entry(phrase.clone())
            .and_modify(|best| {
                if *weight > *best {
                    *best = *weight;
                }
            })
            .or_insert(*weight);
    }

    // Count reading groups per character. rime-essay frequency is aggregated
    // across all readings, so it cannot be attributed to one reading group for a
    // polyphone (e.g. 會 is mostly ㄏㄨㄟˋ but also ㄎㄨㄞˋ); skip such promotions.
    let mut char_group_count: HashMap<String, usize> = HashMap::new();
    for chars in groups.values() {
        for character in chars.keys() {
            *char_group_count.entry(character.clone()).or_insert(0) += 1;
        }
    }

    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();
    for (qstring, chars) in &groups {
        if chars.len() < 2 {
            continue;
        }
        seen += 1;
        let candidates = chars
            .keys()
            .filter_map(|character| essay_freq.get(character).map(|freq| (character, *freq)))
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            skipped += 1;
            continue;
        };

        let mut candidates = candidates;
        candidates.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));

        let mut selected = None;
        for (winner, winner_freq) in candidates {
            // A polyphone's essay frequency belongs mostly to a different reading,
            // so it must not out-rank the group's true top character.
            if char_group_count.get(winner).copied().unwrap_or(0) > 1 {
                continue;
            }
            let winner_weight = chars.get(winner).copied().unwrap_or(f64::NEG_INFINITY);
            let strongest_competitor = chars
                .iter()
                .filter(|(character, _weight)| *character != winner)
                .max_by(|left, right| {
                    left.1
                        .partial_cmp(right.1)
                        .unwrap()
                        .then_with(|| left.0.cmp(right.0))
                });
            let Some((competitor, competitor_weight)) = strongest_competitor else {
                continue;
            };
            if winner_weight > *competitor_weight {
                continue;
            };
            let has_strong_phrase_evidence = phrase_evidence
                .get(&(qstring.clone(), winner.clone()))
                .is_some_and(|(_best_weight, support_count)| {
                    *support_count >= SINGLE_CHAR_HOMOPHONE_RERANK_PHRASE_EVIDENCE_MIN_SUPPORT
                });
            if !has_strong_phrase_evidence
                && *competitor_weight - winner_weight > SINGLE_CHAR_HOMOPHONE_RERANK_MAX_WEIGHT_GAP
            {
                continue;
            }
            let Some(competitor_freq) = essay_freq.get(competitor).copied() else {
                continue;
            };
            let required_ratio = if has_strong_phrase_evidence {
                min_ratio.min(SINGLE_CHAR_HOMOPHONE_RERANK_PHRASE_EVIDENCE_MIN_RATIO)
            } else {
                min_ratio
            };
            if (winner_freq as f64) < required_ratio * (competitor_freq as f64) {
                continue;
            }
            selected = Some((
                winner.clone(),
                round6(*competitor_weight + SINGLE_CHAR_HOMOPHONE_RERANK_MARGIN),
            ));
            break;
        }

        let Some((winner, weight)) = selected else {
            skipped += 1;
            continue;
        };
        records.push(SourceRecord {
            qstring: qstring.clone(),
            phrase: winner.clone(),
            weight,
            source_id: RIME_ESSAY_SOURCE_ID,
            tags: format!("unigram,{RIME_ESSAY_SOURCE_ID},homophone-rerank"),
        });
    }

    Ok((dedupe_records(records), seen, skipped))
}

#[cfg(test)]
pub fn parse_rime_overlap_reranks(
    path: &Path,
    cfg: &Config,
    existing_records: &[(String, String, f64)],
    normalization: &RimeNormalization<'_>,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let normalized = read_normalized_rime_essay(path, normalization)?;
    parse_normalized_rime_overlap_reranks(&normalized, cfg, existing_records)
}

pub fn parse_normalized_rime_overlap_reranks(
    normalized: &NormalizedRimeEssay,
    cfg: &Config,
    existing_records: &[(String, String, f64)],
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let mut rime_scores: HashMap<String, RimeScore> = HashMap::new();
    let seen = normalized.seen;
    let mut skipped = normalized.skipped;

    for entry in &normalized.entries {
        let phrase = entry.phrase.clone();
        let score = entry.score;
        if score < cfg.rime_essay_min_score
            || !phrase_candidate(&phrase, 2, cfg.max_phrase_codepoints)
        {
            skipped += 1;
            continue;
        }
        rime_scores
            .entry(phrase)
            .and_modify(|existing| {
                if score > existing.score {
                    *existing = RimeScore {
                        score,
                        converted: !entry.conversion_tags.is_empty(),
                    };
                } else if score == existing.score {
                    existing.converted |= !entry.conversion_tags.is_empty();
                }
            })
            .or_insert(RimeScore {
                score,
                converted: !entry.conversion_tags.is_empty(),
            });
    }

    let mut qstring_groups: HashMap<String, Vec<(String, f64, RimeScore)>> = HashMap::new();
    for (qstring, phrase, current_weight) in existing_records {
        let phrase_len = phrase.chars().count();
        if phrase_len < 2
            || phrase_len > cfg.max_phrase_codepoints
            || qstring.chars().count() != phrase_len * 2
        {
            continue;
        }
        if let Some(score) = rime_scores.get(phrase) {
            qstring_groups.entry(qstring.clone()).or_default().push((
                phrase.clone(),
                *current_weight,
                *score,
            ));
        }
    }

    let mut records = Vec::new();
    for (qstring, mut group) in qstring_groups {
        if group.len() < 2 {
            continue;
        }
        if group.iter().any(|(_phrase, current_weight, _score)| {
            *current_weight >= RIME_OVERLAP_RERANK_STRONG_GROUP_THRESHOLD
        }) {
            continue;
        }
        group.sort_by(|left, right| {
            left.2
                .score
                .cmp(&right.2.score)
                .then_with(|| left.0.cmp(&right.0))
        });

        let mut floor = f64::NEG_INFINITY;
        let mut floor_score: i64 = 0;
        for (phrase, current_weight, score) in group {
            let significant_gap = floor_score <= 0
                || (score.score as f64)
                    >= (floor_score as f64) * RIME_OVERLAP_RERANK_MIN_SCORE_RATIO;
            let minimum_weight = if floor.is_finite() && significant_gap {
                floor + RIME_OVERLAP_RERANK_MARGIN
            } else {
                current_weight
            };
            let proposed_weight = current_weight
                .max(minimum_weight.min(current_weight + RIME_OVERLAP_RERANK_MAX_BOOST));
            let applied_weight = if proposed_weight > current_weight
                && proposed_weight <= RIME_OVERLAP_RERANK_MAX_WEIGHT
            {
                records.push(SourceRecord {
                    qstring: qstring.clone(),
                    phrase,
                    weight: round6(proposed_weight),
                    source_id: RIME_ESSAY_SOURCE_ID,
                    tags: rime_rerank_tags("overlap-rerank", score.converted),
                });
                proposed_weight
            } else {
                current_weight
            };
            floor = floor.max(applied_weight);
            floor_score = floor_score.max(score.score);
        }
    }

    Ok((dedupe_records(records), seen, skipped))
}

#[cfg(test)]
pub fn parse_rime_existing_phrase_reranks(
    path: &Path,
    cfg: &Config,
    existing_records: &[(String, String, f64)],
    existing_qstring_weights: &HashMap<String, f64>,
    normalization: &RimeNormalization<'_>,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let normalized = read_normalized_rime_essay(path, normalization)?;
    parse_normalized_rime_existing_phrase_reranks(
        &normalized,
        cfg,
        existing_records,
        existing_qstring_weights,
    )
}

pub fn parse_normalized_rime_existing_phrase_reranks(
    normalized: &NormalizedRimeEssay,
    cfg: &Config,
    existing_records: &[(String, String, f64)],
    existing_qstring_weights: &HashMap<String, f64>,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let mut rime_scores: HashMap<String, RimeScore> = HashMap::new();
    let seen = normalized.seen;
    let mut skipped = normalized.skipped;
    let mut max_score = 1;

    for entry in &normalized.entries {
        let phrase = entry.phrase.clone();
        let score = entry.score;
        if score < cfg.rime_essay_min_score
            || !phrase_candidate(&phrase, 2, cfg.max_phrase_codepoints)
        {
            skipped += 1;
            continue;
        }
        max_score = max_score.max(score);
        rime_scores
            .entry(phrase)
            .and_modify(|existing| {
                if score > existing.score {
                    *existing = RimeScore {
                        score,
                        converted: !entry.conversion_tags.is_empty(),
                    };
                } else if score == existing.score {
                    existing.converted |= !entry.conversion_tags.is_empty();
                }
            })
            .or_insert(RimeScore {
                score,
                converted: !entry.conversion_tags.is_empty(),
            });
    }

    let mut records = Vec::new();
    for (qstring, phrase, current_weight) in existing_records {
        let phrase_len = phrase.chars().count();
        if phrase_len < 2
            || phrase_len > cfg.max_phrase_codepoints
            || qstring.chars().count() != phrase_len * 2
        {
            continue;
        }
        let Some(score) = rime_scores.get(phrase) else {
            continue;
        };
        let base_weight = rime_weight(score.score, max_score);
        let split_weight =
            rime_split_rerank_weight(base_weight, qstring, phrase_len, existing_qstring_weights);
        let proposed_weight =
            split_weight.min(round6(base_weight + RIME_EXISTING_RERANK_MAX_SPLIT_BOOST));
        if proposed_weight > *current_weight {
            records.push(SourceRecord {
                qstring: qstring.clone(),
                phrase: phrase.clone(),
                weight: proposed_weight,
                source_id: RIME_ESSAY_SOURCE_ID,
                tags: rime_rerank_tags("existing-rerank", score.converted),
            });
        }
    }

    Ok((dedupe_records(records), seen, skipped))
}

pub fn phrase_split_rerank_records(
    existing_records: &[(String, String, f64)],
    existing_qstring_weights: &HashMap<String, f64>,
) -> Vec<SourceRecord> {
    let mut records = Vec::new();

    for (qstring, phrase, current_weight) in existing_records {
        let phrase_len = phrase.chars().count();
        if phrase_len < 2 || qstring.chars().count() != phrase_len * 2 {
            continue;
        }
        let Some(best_split) = best_split_weight(qstring, phrase_len, existing_qstring_weights)
        else {
            continue;
        };
        if best_split + PHRASE_SPLIT_RERANK_MARGIN <= *current_weight {
            continue;
        }
        if best_split - current_weight > PHRASE_SPLIT_RERANK_MAX_GAP {
            continue;
        }

        records.push(SourceRecord {
            qstring: qstring.clone(),
            phrase: phrase.clone(),
            weight: round6(
                (best_split + PHRASE_SPLIT_RERANK_MARGIN).min(PHRASE_SPLIT_RERANK_CEILING),
            ),
            source_id: OVERLAY_SOURCE_ID,
            tags: format!("unigram,{OVERLAY_SOURCE_ID},generated,phrase-split-rerank"),
        });
    }

    dedupe_records(records)
}

pub fn parse_conversion_rules(path: &Path) -> Result<(Vec<ConversionRule>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();

    for (line_number, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(3, '\t').collect::<Vec<_>>();
        if parts.len() < 3
            || !phrase_candidate(parts[0], 1, usize::MAX)
            || !phrase_candidate(parts[1], 1, usize::MAX)
            || parts[0].chars().count() != parts[1].chars().count()
        {
            skipped += 1;
            continue;
        }
        if parts[2].trim().is_empty() {
            bail!(
                "missing conversion rule tags {}:{}",
                path.display(),
                line_number + 1
            );
        }
        records.push(ConversionRule {
            from: parts[0].to_string(),
            to: parts[1].to_string(),
            tags: parts[2].to_string(),
        });
    }

    Ok((records, seen, skipped))
}

pub fn parse_auto_hotwords_overlay(
    path: &Path,
    cfg: &Config,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    parse_overlay_records(path, cfg, CHIAKEY_AUTO_HOTWORDS_SOURCE_ID)
}

fn parse_overlay_records(
    path: &Path,
    cfg: &Config,
    source_id: &'static str,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();

    for (line_number, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(3, '\t').collect::<Vec<_>>();
        if parts.len() < 3 || !phrase_candidate(parts[0], 1, cfg.max_phrase_codepoints) {
            skipped += 1;
            continue;
        }
        let weight: f64 = parts[1].parse().with_context(|| {
            format!(
                "invalid overlay weight {}:{}",
                path.display(),
                line_number + 1
            )
        })?;
        records.push(SourceRecord {
            qstring: String::new(),
            phrase: parts[0].to_string(),
            weight,
            source_id,
            tags: format!("unigram,{}", parts[2]),
        });
    }

    Ok((records, seen, skipped))
}

pub fn parse_explicit_overlay(
    path: &Path,
    cfg: &Config,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    parse_explicit_records(path, cfg, OVERLAY_SOURCE_ID)
}

pub fn parse_chiaki_web_overlay(
    path: &Path,
    cfg: &Config,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    parse_explicit_records(path, cfg, CHIAKI_WEB_OVERLAY_SOURCE_ID)
}

pub fn parse_modern_unigrams(
    path: &Path,
    cfg: &Config,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    parse_explicit_records(path, cfg, OVERLAY_SOURCE_ID)
}

// Log-prob ceiling for calibrated bigrams; keeps a boosted edge from exceeding ~prob 1.
const BIGRAM_PROB_CEILING: f64 = -0.05;
const BIGRAM_JOINED_PHRASE_MARGIN: f64 = 0.01;
const BIGRAM_JOINED_PHRASE_MAX_WEIGHT: f64 = RIME_SPLIT_RERANK_MAX_WEIGHT;
const BIGRAM_JOINED_PHRASE_MAX_PREVIOUS_GAP: f64 = SINGLE_CHAR_HOMOPHONE_RERANK_MAX_WEIGHT_GAP;

pub fn parse_bigram_overlay(
    path: &Path,
    cfg: &Config,
) -> Result<(Vec<BigramRecord>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();

    for (line_number, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(4, '\t').collect::<Vec<_>>();
        if parts.len() < 4
            || parts[0].is_empty()
            || (parts[1].is_empty() && parts[2].is_empty())
            || (!parts[1].is_empty() && !phrase_candidate(parts[1], 1, cfg.max_phrase_codepoints))
            || (!parts[2].is_empty() && !phrase_candidate(parts[2], 1, cfg.max_phrase_codepoints))
        {
            skipped += 1;
            continue;
        }
        let probability: f64 = parts[3].parse().with_context(|| {
            format!(
                "invalid bigram probability {}:{}",
                path.display(),
                line_number + 1
            )
        })?;
        if !probability.is_finite() {
            bail!(
                "invalid non-finite bigram probability {}:{}",
                path.display(),
                line_number + 1
            );
        }
        records.push(BigramRecord {
            qstring: parts[0].to_string(),
            previous: parts[1].to_string(),
            current: parts[2].to_string(),
            probability,
        });
    }

    Ok((dedupe_bigram_records(records), seen, skipped))
}

// Re-anchor a source's bigram log-probs to the unigram the walker compares against:
//   stored = min( unigram(current, cur_code) + boost + (raw - raw_max_of_source), ceiling )
// boost is how much the source's strongest collocation beats its unigram; the
// (raw - raw_max) term preserves the source's own confidence ranking, so weaker
// pairs fall below the unigram and stay inert. boost == 0 is raw passthrough.
//
// The anchor is keyed by (current, cur_code), not by `current` alone: a row fires
// only at the node its cur_code encodes, so a row bound to a polyphonic word's
// secondary reading must be measured against that reading's unigram. Keying by text
// would anchor every reading to the strongest one and over-boost the rest.
/// Word frequencies from the 國教院 通用詞頻表, used only to order candidates
/// that share a weight (see `db::reorder_unigrams`). Words absent from the
/// table are treated as zero: it covers 163,701 words, so not being in it is
/// itself evidence of rarity.
pub fn parse_word_frequency(path: &Path) -> Result<(Vec<(String, f64)>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut seen = 0;
    let mut skipped = 0;

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let mut fields = line.split('\t');
        let (Some(word), Some(value)) = (fields.next(), fields.next()) else {
            skipped += 1;
            continue;
        };
        let Ok(per_million) = value.parse::<f64>() else {
            skipped += 1;
            continue;
        };
        if word.is_empty() || per_million < 0.0 {
            skipped += 1;
            continue;
        }
        records.push((word.to_string(), per_million));
    }

    Ok((records, seen, skipped))
}

pub fn calibrate_bigram_boost(
    mut records: Vec<BigramRecord>,
    boost: f64,
    unigram_by_current_and_qstring: &HashMap<(String, String), f64>,
) -> Vec<BigramRecord> {
    if boost == 0.0 || records.is_empty() {
        return records;
    }
    let raw_max = records
        .iter()
        .map(|record| record.probability)
        .fold(f64::NEG_INFINITY, f64::max);
    for record in &mut records {
        let Some((_, cur_qstring)) = record.qstring.split_once(' ') else {
            continue;
        };
        // No unigram for current at this reading (e.g. boundary bigrams): leave raw,
        // it is the only candidate at that node anyway.
        if let Some(unigram) =
            unigram_by_current_and_qstring.get(&(record.current.clone(), cur_qstring.to_string()))
        {
            record.probability =
                (unigram + boost + (record.probability - raw_max)).min(BIGRAM_PROB_CEILING);
        }
    }
    records
}

const PMI_BIGRAM_LAMBDA: f64 = 0.5;
pub const PMI_BIGRAM_NEW_ROWS: usize = 400_000;
const PMI_BIGRAM_MANUAL_MARGIN: f64 = 0.001;

pub struct PmiPair {
    pub previous: String,
    pub current: String,
    pub pmi: f64,
}

pub struct PmiBigramPlan {
    pub raised: Vec<BigramRecord>,
    pub added: Vec<BigramRecord>,
}

pub fn parse_pmi_pairs(path: &Path) -> Result<(Vec<PmiPair>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let mut pairs = Vec::new();
    let mut seen = 0;
    let mut skipped = 0;
    for (line_number, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.split('\t').collect::<Vec<_>>();
        if parts.len() != 3 || parts[0].is_empty() || parts[1].is_empty() {
            skipped += 1;
            continue;
        }
        let pmi: f64 = parts[2]
            .parse()
            .with_context(|| format!("invalid pmi {}:{}", path.display(), line_number + 1))?;
        if !pmi.is_finite() || pmi <= 0.0 {
            skipped += 1;
            continue;
        }
        pairs.push(PmiPair {
            previous: parts[0].to_string(),
            current: parts[1].to_string(),
            pmi,
        });
    }
    Ok((pairs, seen, skipped))
}

// Pairs come best first; existing rows are only ever raised, new rows fill up to `new_rows`.
pub fn plan_pmi_bigrams(
    pairs: &[PmiPair],
    readings_by_word: &HashMap<String, Vec<String>>,
    words_by_reading: &HashMap<String, HashSet<String>>,
    unigram_by_current_and_qstring: &HashMap<(String, String), f64>,
    existing: &HashMap<(String, String, String), f64>,
    manual: &[BigramRecord],
    new_rows: usize,
) -> PmiBigramPlan {
    let manual_keys: HashSet<(&str, &str, &str)> = manual
        .iter()
        .map(|r| (r.qstring.as_str(), r.previous.as_str(), r.current.as_str()))
        .collect();
    let mut manual_caps: HashMap<(&str, &str), f64> = HashMap::new();
    for r in manual {
        let cap = manual_caps
            .entry((r.qstring.as_str(), r.previous.as_str()))
            .or_insert(f64::INFINITY);
        *cap = cap.min(r.probability - PMI_BIGRAM_MANUAL_MARGIN);
    }

    let mut plan = PmiBigramPlan {
        raised: Vec::new(),
        added: Vec::new(),
    };
    let mut planned: HashSet<(String, String, String)> = HashSet::new();
    let empty = Vec::new();
    for pair in pairs {
        let joined = format!("{}{}", pair.previous, pair.current);
        for qv in readings_by_word.get(&pair.previous).unwrap_or(&empty) {
            for qw in readings_by_word.get(&pair.current).unwrap_or(&empty) {
                // Boosting the split would outvote the lexicon word spelled by the joined reading.
                if words_by_reading
                    .get(&format!("{qv}{qw}"))
                    .is_some_and(|words| words.iter().any(|w| *w != joined))
                {
                    continue;
                }
                let qstring = format!("{qv} {qw}");
                if manual_keys.contains(&(
                    qstring.as_str(),
                    pair.previous.as_str(),
                    pair.current.as_str(),
                )) {
                    continue;
                }
                let Some(unigram) =
                    unigram_by_current_and_qstring.get(&(pair.current.clone(), qw.clone()))
                else {
                    continue;
                };
                let mut score = (unigram + PMI_BIGRAM_LAMBDA * pair.pmi).min(BIGRAM_PROB_CEILING);
                if let Some(cap) = manual_caps.get(&(qstring.as_str(), pair.previous.as_str())) {
                    score = score.min(*cap);
                }
                let key = (qstring, pair.previous.clone(), pair.current.clone());
                if !planned.insert(key.clone()) {
                    continue;
                }
                let record = BigramRecord {
                    qstring: key.0.clone(),
                    previous: key.1.clone(),
                    current: key.2.clone(),
                    probability: round6(score),
                };
                match existing.get(&key) {
                    Some(old) if record.probability > *old => plan.raised.push(record),
                    Some(_) => {}
                    None if plan.added.len() < new_rows => plan.added.push(record),
                    None => {}
                }
            }
        }
    }
    plan
}

pub fn joined_phrase_records_from_bigrams(
    records: &[BigramRecord],
    existing_phrases: &HashSet<String>,
    qstring_weights: &HashMap<String, f64>,
    phrase_weights: &HashMap<String, f64>,
    max_phrase_codepoints: usize,
    source_id: &'static str,
) -> Vec<SourceRecord> {
    let mut joined_records = Vec::new();

    for record in records {
        if record.previous.is_empty() || record.current.is_empty() {
            continue;
        }
        let Some((previous_qstring, current_qstring)) = record.qstring.split_once(' ') else {
            continue;
        };
        if record.previous.chars().count() != 1 || record.current.chars().count() < 2 {
            continue;
        }
        let Some(previous_weight) = phrase_weights.get(&record.previous) else {
            continue;
        };
        let Some(previous_qstring_weight) = qstring_weights.get(previous_qstring) else {
            continue;
        };
        let previous_gap = previous_qstring_weight - previous_weight;
        if previous_gap <= 0.0 || previous_gap > BIGRAM_JOINED_PHRASE_MAX_PREVIOUS_GAP {
            continue;
        }

        let phrase = format!("{}{}", record.previous, record.current);
        if existing_phrases.contains(&phrase)
            || !phrase_candidate(&phrase, 2, max_phrase_codepoints)
        {
            continue;
        }

        let qstring = format!("{previous_qstring}{current_qstring}");
        if qstring.chars().count() != phrase.chars().count() * 2 {
            continue;
        }

        let Some(current_weight) = qstring_weights.get(current_qstring) else {
            continue;
        };

        let weight = round6(
            (previous_qstring_weight + current_weight + BIGRAM_JOINED_PHRASE_MARGIN)
                .min(BIGRAM_JOINED_PHRASE_MAX_WEIGHT),
        );
        joined_records.push(SourceRecord {
            qstring,
            phrase,
            weight,
            source_id,
            tags: format!("unigram,{source_id},bigram-joined-phrase"),
        });
    }

    dedupe_records(joined_records)
}

fn parse_explicit_records(
    path: &Path,
    cfg: &Config,
    source_id: &'static str,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();

    for (line_number, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(4, '\t').collect::<Vec<_>>();
        if parts.len() < 4
            || parts[0].is_empty()
            || !phrase_candidate(parts[1], 1, cfg.max_phrase_codepoints)
        {
            skipped += 1;
            continue;
        }
        let weight: f64 = parts[2].parse().with_context(|| {
            format!(
                "invalid explicit overlay weight {}:{}",
                path.display(),
                line_number + 1
            )
        })?;
        records.push(SourceRecord {
            qstring: parts[0].to_string(),
            phrase: parts[1].to_string(),
            weight,
            source_id,
            tags: format!("unigram,{}", parts[3]),
        });
    }

    Ok((dedupe_records(records), seen, skipped))
}

pub fn phrase_evidence_character_records(
    evidence: &[(String, String, f64, f64, usize)],
) -> Vec<SourceRecord> {
    let records = evidence
        .iter()
        .filter_map(
            |(qstring, phrase, current_weight, best_phrase_weight, support_count)| {
                if *support_count < LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_MIN_SUPPORT
                    || *current_weight > LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_CURRENT_THRESHOLD
                {
                    return None;
                }

                let proposed_weight = (*best_phrase_weight
                    - LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_PENALTY)
                    .min(LIBCHEWING_CHARACTER_PHRASE_EVIDENCE_MAX_WEIGHT);
                if proposed_weight <= *current_weight {
                    return None;
                }

                Some(SourceRecord {
                    qstring: qstring.clone(),
                    phrase: phrase.clone(),
                    weight: round6(proposed_weight),
                    source_id: LIBCHEWING_SOURCE_ID,
                    tags: format!("unigram,{LIBCHEWING_SOURCE_ID},character-phrase-evidence"),
                })
            },
        )
        .collect::<Vec<_>>();
    dedupe_records(records)
}

pub fn post_supplement_phrase_evidence_character_records(
    evidence: &[(String, String, f64, f64, usize)],
) -> Vec<SourceRecord> {
    let records = evidence
        .iter()
        .filter_map(
            |(qstring, phrase, current_weight, best_phrase_weight, _support_count)| {
                if *current_weight > POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_CURRENT_THRESHOLD {
                    return None;
                }

                let proposed_weight = (*best_phrase_weight
                    - POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_PENALTY)
                    .min(POST_SUPPLEMENT_CHARACTER_PHRASE_EVIDENCE_MAX_WEIGHT);
                if proposed_weight <= *current_weight {
                    return None;
                }

                Some(SourceRecord {
                    qstring: qstring.clone(),
                    phrase: phrase.clone(),
                    weight: round6(proposed_weight),
                    source_id: GENERATED_CHARACTER_EVIDENCE_SOURCE_ID,
                    tags: format!(
                        "unigram,{GENERATED_CHARACTER_EVIDENCE_SOURCE_ID},post-supplement,character-phrase-evidence"
                    ),
                })
            },
        )
        .collect::<Vec<_>>();
    dedupe_records(records)
}

#[cfg(test)]
pub fn parse_variant_demotions(path: &Path) -> Result<(Vec<VariantDemotionRecord>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();

    for (line_number, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(3, '\t').collect::<Vec<_>>();
        if parts.len() < 3 || !phrase_candidate(parts[0], 1, 1) {
            skipped += 1;
            continue;
        }
        let max_weight: f64 = parts[1].parse().with_context(|| {
            format!(
                "invalid variant demotion weight {}:{}",
                path.display(),
                line_number + 1
            )
        })?;
        if !max_weight.is_finite() {
            bail!(
                "invalid non-finite variant demotion weight {}:{}",
                path.display(),
                line_number + 1
            );
        }
        records.push(VariantDemotionRecord {
            phrase: parts[0].to_string(),
            max_weight,
            tags: format!("unigram,{}", parts[2]),
        });
    }

    Ok((records, seen, skipped))
}

pub fn generate_opencc_variant_demotions(
    unigram_rows: &[(String, String, f64)],
    opencc_binary: &Path,
    opencc_config: &Path,
) -> Result<(Vec<SourceRecord>, usize, usize)> {
    let mut phrases = unigram_rows
        .iter()
        .map(|(_qstring, phrase, _weight)| phrase.clone())
        .collect::<Vec<_>>();
    phrases.sort();
    phrases.dedup();

    let converted = opencc::convert_lines(opencc_binary, opencc_config, &phrases)?;
    let converted_by_phrase = phrases
        .into_iter()
        .zip(converted)
        .filter(|(phrase, converted)| phrase != converted)
        .collect::<HashMap<_, _>>();

    let mut best_weight_by_key: HashMap<(String, String), f64> = HashMap::new();
    for (qstring, phrase, weight) in unigram_rows {
        best_weight_by_key
            .entry((qstring.clone(), phrase.clone()))
            .and_modify(|existing| *existing = existing.max(*weight))
            .or_insert(*weight);
    }

    let mut records_by_key: HashMap<(String, String), SourceRecord> = HashMap::new();
    let mut skipped = 0;
    for ((qstring, phrase), weight) in &best_weight_by_key {
        let Some(counterpart) = converted_by_phrase.get(phrase) else {
            skipped += 1;
            continue;
        };
        let Some(counterpart_weight) =
            best_weight_by_key.get(&(qstring.clone(), counterpart.clone()))
        else {
            skipped += 1;
            continue;
        };
        let max_weight = round6(counterpart_weight - OPENCC_VARIANT_DEMOTION_MARGIN);
        if *weight <= max_weight {
            skipped += 1;
            continue;
        }
        records_by_key.insert(
            (qstring.clone(), phrase.clone()),
            SourceRecord {
                qstring: qstring.clone(),
                phrase: phrase.clone(),
                weight: max_weight,
                source_id: OPENCC_VARIANT_SOURCE_ID,
                tags: format!(
                    "unigram,{OPENCC_VARIANT_SOURCE_ID},opencc-t2tw-counterpart,traditional-preference,{counterpart}"
                ),
            },
        );
    }

    let mut records = records_by_key.into_values().collect::<Vec<_>>();
    records.sort_by(|left, right| {
        left.qstring
            .cmp(&right.qstring)
            .then_with(|| left.phrase.cmp(&right.phrase))
    });
    Ok((records, best_weight_by_key.len(), skipped))
}

pub fn person_pronoun_counterpart(phrase: &str) -> Option<String> {
    let mut changed = false;
    let counterpart = phrase
        .chars()
        .map(
            |c| match PERSON_PRONOUN_VARIANTS.iter().find(|(v, _)| *v == c) {
                Some((_, base)) => {
                    changed = true;
                    *base
                }
                None => c,
            },
        )
        .collect::<String>();
    changed.then_some(counterpart)
}

// OpenCC t2tw leaves 她/它/妳 and friends untouched, so the variant demotions
// never catch them. Run this last among unigram-weight imports so it always
// caps against each 人-radical counterpart's final weight.
pub fn generate_person_pronoun_variant_demotions(
    unigram_rows: &[(String, String, f64)],
) -> (Vec<SourceRecord>, usize, usize) {
    generate_counterpart_demotions(
        unigram_rows,
        person_pronoun_counterpart,
        PERSON_PRONOUN_VARIANT_SOURCE_ID,
        "person-pronoun-counterpart",
    )
}

pub fn parse_variant_preferences(path: &Path) -> Result<HashMap<String, String>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut preferred_by_variant = HashMap::new();
    for (line_number, line) in content.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let parts = line.split('\t').collect::<Vec<_>>();
        if parts.len() != 2
            || parts
                .iter()
                .any(|part| part.is_empty() || part.trim() != *part)
            || parts[0] == parts[1]
        {
            bail!(
                "{}:{}: expected preferred<TAB>variant",
                path.display(),
                line_number + 1
            );
        }
        if preferred_by_variant
            .insert(parts[1].to_string(), parts[0].to_string())
            .is_some()
        {
            bail!(
                "{}:{}: duplicate variant {}",
                path.display(),
                line_number + 1,
                parts[1]
            );
        }
    }
    // A preferred word that is also a variant makes the cap and fold order-dependent.
    if let Some(variant) = preferred_by_variant
        .values()
        .find(|preferred| preferred_by_variant.contains_key(*preferred))
    {
        bail!(
            "{}: {variant} is listed both as preferred and as a variant",
            path.display()
        );
    }
    Ok(preferred_by_variant)
}

pub fn reject_variant_bigram_rows(
    path: &Path,
    preferred_by_variant: &HashMap<String, String>,
) -> Result<()> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    for (line_number, line) in content.lines().enumerate() {
        if line.starts_with('#') {
            continue;
        }
        if let Some(variant) = line
            .split('\t')
            .skip(1)
            .take(2)
            .find(|word| preferred_by_variant.contains_key(*word))
        {
            bail!(
                "{}:{}: {variant} is a listed variant; write {} instead",
                path.display(),
                line_number + 1,
                preferred_by_variant[variant]
            );
        }
    }
    Ok(())
}

pub fn generate_variant_preference_demotions(
    unigram_rows: &[(String, String, f64)],
    preferred_by_variant: &HashMap<String, String>,
) -> (Vec<SourceRecord>, usize, usize) {
    generate_counterpart_demotions(
        unigram_rows,
        |phrase| preferred_by_variant.get(phrase).cloned(),
        VARIANT_PREFERENCE_SOURCE_ID,
        "variant-preference-counterpart",
    )
}

pub const AGAIN_PHRASE_WEIGHT_FLOOR: f64 = -1.0;
const AGAIN_CHARACTER: &str = "再";

// Each line is the phrase split into words, so every reading combination of its parts is covered.
pub fn parse_again_phrases(path: &Path) -> Result<Vec<Vec<String>>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut phrases = Vec::new();
    let mut seen = HashSet::new();
    for (line_number, line) in content.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let parts = line.split('\t').map(str::to_string).collect::<Vec<_>>();
        if parts.len() < 2
            || parts.iter().any(String::is_empty)
            || parts
                .iter()
                .filter(|part| part.as_str() == AGAIN_CHARACTER)
                .count()
                != 1
            || parts
                .iter()
                .any(|part| part != AGAIN_CHARACTER && part.contains(AGAIN_CHARACTER))
        {
            bail!(
                "{}:{}: expected 再 and its neighbouring words separated by tabs",
                path.display(),
                line_number + 1
            );
        }
        if !seen.insert(parts.concat()) {
            bail!(
                "{}:{}: duplicate phrase {}",
                path.display(),
                line_number + 1,
                parts.concat()
            );
        }
        phrases.push(parts);
    }
    Ok(phrases)
}

// Raises listed 再 phrases to a floor and caps their 在 twin just below, at every
// reading the parts can take; returns (floors, twin caps, seen, skipped).
pub fn generate_again_phrase_policy(
    unigram_rows: &[(String, String, f64)],
    phrases: &[Vec<String>],
) -> (Vec<SourceRecord>, Vec<SourceRecord>, usize, usize) {
    let mut readings: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut weight_by_key: HashMap<(&str, &str), f64> = HashMap::new();
    // Single characters only use their top reading: 說 at ㄕㄨㄟˋ must not get 再說.
    let mut primary: HashMap<&str, (&str, f64)> = HashMap::new();
    for (qstring, phrase, weight) in unigram_rows {
        if phrase.chars().count() == 1
            && !(qstring.starts_with("_punctuation_") || qstring.starts_with("_ctrl_"))
        {
            primary
                .entry(phrase.as_str())
                .and_modify(|best| {
                    if *weight > best.1 || (*weight == best.1 && qstring.as_str() < best.0) {
                        *best = (qstring.as_str(), *weight);
                    }
                })
                .or_insert((qstring.as_str(), *weight));
        }
        let entry = readings.entry(phrase.as_str()).or_default();
        if !entry.contains(&qstring.as_str()) {
            entry.push(qstring.as_str());
        }
        weight_by_key
            .entry((qstring.as_str(), phrase.as_str()))
            .and_modify(|existing| *existing = existing.max(*weight))
            .or_insert(*weight);
    }
    let (mut floors, mut caps, mut seen, mut skipped) = (Vec::new(), Vec::new(), 0, 0);
    for parts in phrases {
        let phrase = parts.concat();
        let twin = phrase.replace(AGAIN_CHARACTER, "在");
        let mut qstrings = vec![String::new()];
        for part in parts {
            let part_readings = match primary.get(part.as_str()) {
                Some((qstring, _)) => vec![*qstring],
                None if part.chars().count() == 1 => Vec::new(),
                None => readings.get(part.as_str()).cloned().unwrap_or_default(),
            };
            qstrings = qstrings
                .iter()
                .flat_map(|prefix| part_readings.iter().map(move |q| format!("{prefix}{q}")))
                .collect();
        }
        // Readings only the whole phrase carries (再怎麼 at ㄇㄜ˙) are floored too.
        if let Some(own) = readings.get(phrase.as_str()) {
            qstrings.extend(own.iter().map(|q| q.to_string()));
        }
        if qstrings.is_empty() {
            skipped += 1;
            continue;
        }
        qstrings.sort();
        qstrings.dedup();
        seen += qstrings.len();
        for qstring in qstrings {
            let current = weight_by_key
                .get(&(qstring.as_str(), phrase.as_str()))
                .copied();
            let weight = current.map_or(AGAIN_PHRASE_WEIGHT_FLOOR, |w| {
                w.max(AGAIN_PHRASE_WEIGHT_FLOOR)
            });
            if current.is_none_or(|w| w < AGAIN_PHRASE_WEIGHT_FLOOR) {
                floors.push(SourceRecord {
                    qstring: qstring.clone(),
                    phrase: phrase.clone(),
                    weight,
                    source_id: AGAIN_PHRASE_SOURCE_ID,
                    tags: format!("unigram,{AGAIN_PHRASE_SOURCE_ID},again-phrase-floor"),
                });
            }
            if weight_by_key.contains_key(&(qstring.as_str(), twin.as_str())) {
                caps.push(SourceRecord {
                    qstring,
                    phrase: twin.clone(),
                    weight: round6(weight - COUNTERPART_DEMOTION_MARGIN),
                    source_id: AGAIN_PHRASE_SOURCE_ID,
                    tags: format!("unigram,{AGAIN_PHRASE_SOURCE_ID},again-phrase-twin,{phrase}"),
                });
            }
        }
    }
    (floors, caps, seen, skipped)
}

// Caps each phrase below its counterpart at the same qstring, using final weights.
fn generate_counterpart_demotions(
    unigram_rows: &[(String, String, f64)],
    counterpart_of: impl Fn(&str) -> Option<String>,
    source_id: &'static str,
    tag: &str,
) -> (Vec<SourceRecord>, usize, usize) {
    let mut best_weight_by_key: HashMap<(String, String), f64> = HashMap::new();
    for (qstring, phrase, weight) in unigram_rows {
        best_weight_by_key
            .entry((qstring.clone(), phrase.clone()))
            .and_modify(|existing| *existing = existing.max(*weight))
            .or_insert(*weight);
    }

    let mut records_by_key: HashMap<(String, String), SourceRecord> = HashMap::new();
    let mut skipped = 0;
    for ((qstring, phrase), weight) in &best_weight_by_key {
        let Some(counterpart) = counterpart_of(phrase) else {
            continue;
        };
        let Some(counterpart_weight) =
            best_weight_by_key.get(&(qstring.clone(), counterpart.clone()))
        else {
            skipped += 1;
            continue;
        };
        let max_weight = round6(counterpart_weight - COUNTERPART_DEMOTION_MARGIN);
        if *weight <= max_weight {
            skipped += 1;
            continue;
        }
        records_by_key.insert(
            (qstring.clone(), phrase.clone()),
            SourceRecord {
                qstring: qstring.clone(),
                phrase: phrase.clone(),
                weight: max_weight,
                source_id,
                tags: format!("unigram,{source_id},{tag},{counterpart}"),
            },
        );
    }

    let mut records = records_by_key.into_values().collect::<Vec<_>>();
    records.sort_by(|left, right| {
        left.qstring
            .cmp(&right.qstring)
            .then_with(|| left.phrase.cmp(&right.phrase))
    });
    let seen = best_weight_by_key.len();
    (records, seen, skipped)
}

// Same shape as parse_variant_demotions but for multi-character fragment caps
// (variant demotions are single-character only). Reuses VariantDemotionRecord
// and db::apply_variant_demotions for the phrase-level weight cap.
pub fn parse_fragment_demotions(path: &Path) -> Result<(Vec<VariantDemotionRecord>, usize, usize)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen = 0;
    let mut skipped = 0;
    let mut records = Vec::new();

    for (line_number, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(3, '\t').collect::<Vec<_>>();
        if parts.len() < 3 || !phrase_candidate(parts[0], 2, 8) {
            skipped += 1;
            continue;
        }
        let max_weight: f64 = parts[1].parse().with_context(|| {
            format!(
                "invalid fragment demotion weight {}:{}",
                path.display(),
                line_number + 1
            )
        })?;
        if !max_weight.is_finite() {
            bail!(
                "invalid non-finite fragment demotion weight {}:{}",
                path.display(),
                line_number + 1
            );
        }
        records.push(VariantDemotionRecord {
            phrase: parts[0].to_string(),
            max_weight,
            tags: format!("unigram,{}", parts[2]),
        });
    }

    Ok((records, seen, skipped))
}

/// Parses `sources/chiaki-modern-overlay/reading-supplements.tsv` — see
/// sources/chiaki-modern-overlay/README.md for format and rationale.
pub fn parse_reading_supplements(
    path: &Path,
) -> Result<(HashMap<String, Vec<(String, String)>>, usize, usize)> {
    if !path.exists() {
        return Ok((HashMap::new(), 0, 0));
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut readings: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut seen = 0;
    let mut skipped = 0;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let parts = line.splitn(3, '\t').collect::<Vec<_>>();
        if parts.len() < 3 || parts[0].is_empty() || parts[1].is_empty() {
            skipped += 1;
            continue;
        }
        let qstring = parts[0].to_string();
        let phrase = parts[1].to_string();
        let tags = parts[2].to_string();
        let entry = readings.entry(phrase).or_default();
        if !entry.iter().any(|(existing, _)| *existing == qstring) {
            entry.push((qstring, tags));
        }
    }
    Ok((readings, seen, skipped))
}

pub const READING_SUPPLEMENTS_SOURCE_ID: &str = "reading-supplements";

/// Applies `reading-supplements.tsv` on top of an already fully-merged
/// lexicon (run after `explicit.tsv`) — see
/// sources/chiaki-modern-overlay/README.md for the weight/conflict rules.
pub fn reading_supplement_records(
    readings: &HashMap<String, Vec<(String, String)>>,
    existing_exact_keys: &HashSet<(String, String)>,
    existing_phrase_weights: &HashMap<String, f64>,
    existing_qstring_weights: &HashMap<String, f64>,
) -> (Vec<SourceRecord>, usize, usize) {
    let mut records = Vec::new();
    let mut seen = 0;
    let mut skipped = 0;
    for (phrase, entries) in readings {
        let Some(&phrase_weight) = existing_phrase_weights.get(phrase) else {
            skipped += entries.len();
            continue;
        };
        for (qstring, tags) in entries {
            seen += 1;
            if existing_exact_keys.contains(&(qstring.clone(), phrase.clone())) {
                skipped += 1;
                continue;
            }
            let weight = match existing_qstring_weights.get(qstring) {
                Some(existing) => {
                    round6((existing - READING_SUPPLEMENT_CONFLICT_MARGIN).min(phrase_weight))
                }
                None => phrase_weight,
            };
            records.push(SourceRecord {
                qstring: qstring.clone(),
                phrase: phrase.clone(),
                weight,
                source_id: READING_SUPPLEMENTS_SOURCE_ID,
                tags: format!(
                    "unigram,{READING_SUPPLEMENTS_SOURCE_ID},supplemental-reading,{tags}"
                ),
            });
        }
    }
    (dedupe_records(records), seen, skipped)
}

pub fn infer_overlay_qstrings(
    records: Vec<SourceRecord>,
    char_readings: &HashMap<String, String>,
) -> (Vec<SourceRecord>, usize) {
    let mut skipped = 0;
    let mut inferred = Vec::new();
    for mut record in records {
        let mut qstring = String::new();
        let mut ok = true;
        for character in record.phrase.chars() {
            let key = character.to_string();
            match char_readings.get(&key) {
                Some(reading) => qstring.push_str(reading),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            record.qstring = qstring;
            inferred.push(record);
        } else {
            skipped += 1;
        }
    }
    (dedupe_records(inferred), skipped)
}

pub fn dedupe_records(records: Vec<SourceRecord>) -> Vec<SourceRecord> {
    let mut map: HashMap<(String, String), SourceRecord> = HashMap::new();
    for record in records {
        let key = (record.qstring.clone(), record.phrase.clone());
        match map.get(&key) {
            Some(existing) if existing.weight >= record.weight => {}
            _ => {
                map.insert(key, record);
            }
        }
    }
    map.into_values().collect()
}

pub fn dedupe_bigram_records(records: Vec<BigramRecord>) -> Vec<BigramRecord> {
    let mut map: HashMap<(String, String, String), BigramRecord> = HashMap::new();
    for record in records {
        let key = (
            record.qstring.clone(),
            record.previous.clone(),
            record.current.clone(),
        );
        match map.get(&key) {
            Some(existing) if existing.probability >= record.probability => {}
            _ => {
                map.insert(key, record);
            }
        }
    }
    map.into_values().collect()
}

pub fn format_weight(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        let text = format!("{value:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn read_normalized_rime_essay(
    path: &Path,
    normalization: &RimeNormalization<'_>,
) -> Result<NormalizedRimeEssay> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut rows = Vec::new();
    let mut seen = 0;
    let mut skipped = 0;

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        seen += 1;
        let Some((phrase, score_text)) = line.split_once('\t') else {
            skipped += 1;
            continue;
        };
        let Some(score) = parse_i64(score_text) else {
            skipped += 1;
            continue;
        };
        rows.push((phrase.to_string(), score));
    }

    let phrases = rows
        .iter()
        .map(|(phrase, _score)| phrase.clone())
        .collect::<Vec<_>>();
    let opencc_phrases = match &normalization.opencc {
        Some(opencc_config) => {
            opencc::convert_lines(opencc_config.binary, opencc_config.config, &phrases)?
        }
        None => phrases.clone(),
    };

    let entries = rows
        .into_iter()
        .zip(opencc_phrases)
        .map(|((original_phrase, score), opencc_phrase)| {
            let mut tags = Vec::new();
            if original_phrase != opencc_phrase {
                tags.push("opencc-t2tw,modern-zh-tw,variant-normalization".to_string());
            }
            let (phrase, mut override_tags) =
                apply_conversion_rules(&opencc_phrase, normalization.conversion_rules);
            tags.append(&mut override_tags);
            RimeEssayEntry {
                phrase,
                score,
                conversion_tags: tags,
            }
        })
        .collect();

    Ok(NormalizedRimeEssay {
        entries,
        seen,
        skipped,
    })
}

fn apply_conversion_rules(
    phrase: &str,
    conversion_rules: &[ConversionRule],
) -> (String, Vec<String>) {
    let mut converted = phrase.to_string();
    let mut tags = Vec::new();
    for rule in conversion_rules {
        if converted.contains(&rule.from) {
            converted = converted.replace(&rule.from, &rule.to);
            tags.push(rule.tags.clone());
        }
    }
    (converted, tags)
}

fn rime_rerank_tags(kind: &str, converted: bool) -> String {
    if converted {
        format!("unigram,{RIME_ESSAY_SOURCE_ID},{kind},conversion-fix")
    } else {
        format!("unigram,{RIME_ESSAY_SOURCE_ID},{kind}")
    }
}

fn parse_libchewing_row(
    row: &StringRecord,
    entry: &LibchewingFile,
    max_score: i64,
    existing_exact_keys: Option<&HashSet<(String, String)>>,
) -> Option<SourceRecord> {
    let phrase = row.get(0)?.to_string();
    let score = parse_i64(row.get(1)?)?;
    let reading = row.get(2)?;
    let (qstring, syllable_count) = qstring_for_bpmf_sequence(reading)?;
    if !phrase_candidate(&phrase, entry.min_codepoints, entry.max_codepoints) {
        return None;
    }
    if syllable_count != phrase.chars().count() {
        return None;
    }
    if existing_exact_keys.is_some_and(|keys| keys.contains(&(qstring.clone(), phrase.clone()))) {
        return None;
    }

    let weight = match entry.weight_mode {
        LibchewingWeightMode::Frequency => libchewing_weight(score, max_score, syllable_count),
        LibchewingWeightMode::CharacterFrequency => libchewing_character_weight(score, max_score),
        LibchewingWeightMode::CharacterFallback => -3.2,
    };
    let tags = format!(
        "unigram,{LIBCHEWING_SOURCE_ID},{}",
        entry.kind.trim_start_matches("libchewing-")
    );
    Some(SourceRecord {
        qstring,
        phrase,
        weight,
        source_id: LIBCHEWING_SOURCE_ID,
        tags,
    })
}

fn libchewing_weight(score: i64, max_score: i64, syllable_count: usize) -> f64 {
    let base = if score <= 0 {
        -2.8
    } else {
        let ratio = ((score + 1) as f64).ln() / ((max_score + 1) as f64).ln();
        -0.25 - (2.35 * (1.0 - ratio))
    };
    let segment_bonus = if syllable_count > 1 && base < LIBCHEWING_PHRASE_SEGMENT_BONUS_THRESHOLD {
        let span =
            LIBCHEWING_PHRASE_SEGMENT_BONUS_THRESHOLD - LIBCHEWING_PHRASE_SEGMENT_BONUS_FULL_AT;
        let progress = ((LIBCHEWING_PHRASE_SEGMENT_BONUS_THRESHOLD - base) / span).clamp(0.0, 1.0);
        LIBCHEWING_PHRASE_SEGMENT_BONUS * progress
    } else {
        0.0
    };
    round6(base + segment_bonus)
}

fn libchewing_character_weight(score: i64, max_score: i64) -> f64 {
    if score <= 0 {
        return -3.25;
    }
    let ratio = ((score + 1) as f64).ln() / ((max_score + 1) as f64).ln();
    // Keep character-frequency rows useful for same-reading character order,
    // while giving explicit phrase rows a small edge over character splits.
    round6(-0.40 - (2.85 * (1.0 - ratio)))
}

fn rime_weight(score: i64, max_score: i64) -> f64 {
    let ratio = ((score + 1) as f64).ln() / ((max_score + 1) as f64).ln();
    round6(-1.35 - (1.85 * (1.0 - ratio)))
}

fn rime_split_rerank_weight(
    base_weight: f64,
    qstring: &str,
    syllable_count: usize,
    existing_qstring_weights: &HashMap<String, f64>,
) -> f64 {
    let best_split = best_split_weight(qstring, syllable_count, existing_qstring_weights)
        .unwrap_or(f64::NEG_INFINITY);

    if best_split.is_finite() && best_split + RIME_SPLIT_RERANK_MARGIN > base_weight {
        if best_split - base_weight > RIME_SPLIT_RERANK_MAX_GAP {
            base_weight
        } else {
            round6(
                (best_split
                    + RIME_SPLIT_RERANK_MARGIN
                    + rime_split_rerank_evidence_bonus(base_weight))
                .min(base_weight + RIME_SPLIT_RERANK_MAX_BOOST)
                .min(RIME_SPLIT_RERANK_MAX_WEIGHT),
            )
        }
    } else {
        base_weight
    }
}

fn rime_split_rerank_evidence_bonus(base_weight: f64) -> f64 {
    let rime_floor = rime_weight(0, 1);
    let rime_ceiling = rime_weight(1, 1);
    let normalized = ((base_weight - rime_floor) / (rime_ceiling - rime_floor)).clamp(0.0, 1.0);
    round6(normalized * RIME_SPLIT_RERANK_MAX_EVIDENCE_BONUS)
}

fn best_split_weight(
    qstring: &str,
    syllable_count: usize,
    existing_qstring_weights: &HashMap<String, f64>,
) -> Option<f64> {
    let mut best_split = f64::NEG_INFINITY;
    for split_syllable in 1..syllable_count {
        let split_at = split_syllable * 2;
        if split_at >= qstring.len() {
            continue;
        }
        let (prefix, suffix) = qstring.split_at(split_at);
        let Some(prefix_weight) = existing_qstring_weights.get(prefix) else {
            continue;
        };
        let Some(suffix_weight) = existing_qstring_weights.get(suffix) else {
            continue;
        };
        best_split = best_split.max(prefix_weight + suffix_weight);
    }

    best_split.is_finite().then_some(best_split)
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::{
        calibrate_bigram_boost, generate_again_phrase_policy,
        generate_person_pronoun_variant_demotions, generate_variant_preference_demotions,
        joined_phrase_records_from_bigrams, libchewing_weight, parse_again_phrases,
        parse_bigram_overlay, parse_conversion_rules, parse_explicit_overlay,
        parse_fragment_demotions, parse_reading_supplements, parse_rime_essay,
        parse_rime_existing_phrase_reranks, parse_rime_overlap_reranks,
        parse_single_char_homophone_reranks, parse_variant_demotions, parse_variant_preferences,
        person_pronoun_counterpart, phrase_evidence_character_records, phrase_split_rerank_records,
        post_supplement_phrase_evidence_character_records, qstring_for_bpmf_sequence,
        reading_supplement_records, reject_variant_bigram_rows, rime_split_rerank_weight, round6,
        RimeNormalization, LIBCHEWING_PHRASE_SEGMENT_BONUS,
        LIBCHEWING_PHRASE_SEGMENT_BONUS_THRESHOLD, RIME_OVERLAP_RERANK_MARGIN,
        RIME_SPLIT_RERANK_MAX_BOOST, SINGLE_CHAR_HOMOPHONE_RERANK_MARGIN,
    };
    use super::{plan_pmi_bigrams, PmiPair, BIGRAM_PROB_CEILING};
    use crate::config::{Config, CHIAKI_WEB_OVERLAY_SOURCE_ID};
    use crate::types::BigramRecord;
    use crate::types::ConversionRule;
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn parses_explicit_overlay_rows() {
        let path = temp_file(
            "explicit-overlay",
            "# qstring\tphrase\tweight\ttags\nrq\t個\t-2.9\tmanual,neutral-tone\n",
        );
        let cfg = test_config();

        let (records, seen, skipped) = parse_explicit_overlay(&path, &cfg).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "rq");
        assert_eq!(records[0].phrase, "個");
        assert_eq!(records[0].weight, -2.9);
        assert_eq!(records[0].tags, "unigram,manual,neutral-tone");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn parses_reading_supplements_rows_with_multiple_readings_per_phrase() {
        let (formal_qstring, _) = qstring_for_bpmf_sequence("ㄕㄟˊ ㄖㄣˊ").unwrap();
        let (colloquial_qstring, _) = qstring_for_bpmf_sequence("ㄕㄟˋ ㄖㄣˊ").unwrap();
        let path = temp_file(
            "reading-supplements",
            &format!(
                "{formal_qstring}\t誰人\tmoedict-reviewed\n{colloquial_qstring}\t誰人\tmoedict-reviewed\n"
            ),
        );

        let (readings, seen, skipped) = parse_reading_supplements(&path).unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        let mut found = readings.get("誰人").cloned().unwrap();
        found.sort();
        let mut expected = vec![
            (formal_qstring, "moedict-reviewed".to_string()),
            (colloquial_qstring, "moedict-reviewed".to_string()),
        ];
        expected.sort();
        assert_eq!(found, expected);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn adds_every_reading_supplement_when_no_conflict() {
        let (formal_qstring, _) = qstring_for_bpmf_sequence("ㄕㄟˊ ㄖㄣˊ").unwrap();
        let (colloquial_qstring, _) = qstring_for_bpmf_sequence("ㄕㄟˋ ㄖㄣˊ").unwrap();
        let readings = HashMap::from([(
            "誰人".to_string(),
            vec![
                (formal_qstring.clone(), "moedict-reviewed".to_string()),
                (colloquial_qstring.clone(), "moedict-reviewed".to_string()),
            ],
        )]);
        let existing_exact_keys = HashSet::new();
        let existing_phrase_weights = HashMap::from([("誰人".to_string(), -1.2)]);
        let existing_qstring_weights = HashMap::new();

        let (records, seen, skipped) = reading_supplement_records(
            &readings,
            &existing_exact_keys,
            &existing_phrase_weights,
            &existing_qstring_weights,
        );

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        let mut found = records
            .iter()
            .map(|record| (record.qstring.clone(), record.weight))
            .collect::<Vec<_>>();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected = vec![(formal_qstring, -1.2), (colloquial_qstring, -1.2)];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            found, expected,
            "both readings should be typeable at the phrase's own weight when neither collides",
        );
        assert!(records[0].tags.contains("moedict-reviewed"));
    }

    #[test]
    fn caps_reading_supplement_below_conflicting_phrase_when_qstrings_collide() {
        let (qstring, _) = qstring_for_bpmf_sequence("ㄇㄠˋ ㄈㄢˋ").unwrap();
        let readings = HashMap::from([(
            "冒犯".to_string(),
            vec![(qstring.clone(), "moedict-reviewed".to_string())],
        )]);
        let existing_exact_keys = HashSet::new();
        let existing_phrase_weights = HashMap::from([("冒犯".to_string(), -0.5)]);
        // A different phrase already legitimately owns this exact reading.
        let existing_qstring_weights = HashMap::from([(qstring.clone(), -0.9)]);

        let (records, _seen, _skipped) = reading_supplement_records(
            &readings,
            &existing_exact_keys,
            &existing_phrase_weights,
            &existing_qstring_weights,
        );

        let maofan = records
            .iter()
            .find(|record| record.phrase == "冒犯")
            .expect("冒犯 should be added");
        assert_eq!(maofan.qstring, qstring);
        assert!(
            maofan.weight < -0.9,
            "must stay strictly below the conflicting phrase's weight, got {}",
            maofan.weight
        );
    }

    #[test]
    fn skips_reading_supplement_already_present_and_phrases_missing_from_lexicon() {
        let (qstring, _) = qstring_for_bpmf_sequence("ㄐㄧㄠˋ ㄒㄩㄝˊ").unwrap();
        let readings = HashMap::from([
            (
                "教學".to_string(),
                vec![(qstring.clone(), "moedict-reviewed".to_string())],
            ),
            (
                "不存在詞".to_string(),
                vec![(qstring.clone(), "moedict-reviewed".to_string())],
            ),
        ]);
        // 教學 already has this exact reading from another source.
        let existing_exact_keys = HashSet::from([(qstring.clone(), "教學".to_string())]);
        let existing_phrase_weights = HashMap::from([("教學".to_string(), -0.7)]);
        let existing_qstring_weights = HashMap::new();

        let (records, _seen, skipped) = reading_supplement_records(
            &readings,
            &existing_exact_keys,
            &existing_phrase_weights,
            &existing_qstring_weights,
        );

        assert!(records.is_empty());
        assert_eq!(skipped, 2);
    }

    #[test]
    fn parses_bigram_overlay_rows() {
        let path = temp_file(
            "bigram-overlay",
            "# qstring\tprevious\tcurrent\tprobability\nrq t4\t個\t人\t-0.1\n",
        );
        let cfg = test_config();

        let (mut records, seen, skipped) = parse_bigram_overlay(&path, &cfg).unwrap();
        records.sort_by(|left, right| left.qstring.cmp(&right.qstring));

        assert_eq!(seen, 1);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "rq t4");
        assert_eq!(records[0].previous, "個");
        assert_eq!(records[0].current, "人");
        assert_eq!(records[0].probability, -0.1);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn calibrate_bigram_boost_anchors_to_unigram_and_preserves_ranking() {
        use crate::types::BigramRecord;
        let bigram = |current: &str, probability: f64| BigramRecord {
            qstring: "x x".to_string(),
            previous: "前".to_string(),
            current: current.to_string(),
            probability,
        };
        // raw_max = -1.0 (the 強 row). unigram(強)=-1.5, unigram(弱)=-1.2.
        let records = vec![bigram("強", -1.0), bigram("弱", -3.0), bigram("無", -1.0)];
        let mut unigrams = HashMap::new();
        unigrams.insert(("強".to_string(), "x".to_string()), -1.5);
        unigrams.insert(("弱".to_string(), "x".to_string()), -1.2);
        // 無 deliberately has no unigram.

        let out = calibrate_bigram_boost(records.clone(), 1.0, &unigrams);
        let by = |c: &str| out.iter().find(|r| r.current == c).unwrap().probability;
        // 強: unigram(-1.5) + boost(1.0) + (raw-raw_max = 0) = -0.5
        assert!((by("強") - (-0.5)).abs() < 1e-9);
        // 弱: unigram(-1.2) + 1.0 + (-3.0 - -1.0 = -2.0) = -2.2 (stays below its unigram -> inert)
        assert!((by("弱") - (-2.2)).abs() < 1e-9);
        assert!(
            by("弱") < -1.2,
            "weaker collocation must fall below its unigram"
        );
        // 無: no unigram -> left as raw
        assert!((by("無") - (-1.0)).abs() < 1e-9);

        // boost == 0 is raw passthrough.
        let passthrough = calibrate_bigram_boost(records, 0.0, &unigrams);
        assert_eq!(
            passthrough
                .iter()
                .find(|r| r.current == "強")
                .unwrap()
                .probability,
            -1.0
        );
    }

    #[test]
    fn calibrate_bigram_boost_anchors_each_reading_to_its_own_qstring() {
        use crate::types::BigramRecord;
        // 粘 is contested at both of its readings: ㄓㄢ (`A:`) and ㄋㄧㄢˊ (`~I`). The
        // two rows must anchor to their own reading's unigram, not to the stronger of
        // the two, or the weaker reading's row gets over-boosted by the gap.
        let records = vec![
            BigramRecord {
                qstring: "前 A:".to_string(),
                previous: "前".to_string(),
                current: "粘".to_string(),
                probability: -0.2,
            },
            BigramRecord {
                qstring: "前 ~I".to_string(),
                previous: "前".to_string(),
                current: "粘".to_string(),
                probability: -0.2,
            },
        ];
        let mut unigrams = HashMap::new();
        unigrams.insert(("粘".to_string(), "A:".to_string()), -1.4);
        unigrams.insert(("粘".to_string(), "~I".to_string()), -2.6);

        let out = calibrate_bigram_boost(records, 1.0, &unigrams);
        let by = |code: &str| {
            out.iter()
                .find(|r| r.qstring.ends_with(code))
                .unwrap()
                .probability
        };
        // raw - raw_max == 0 for both, so each lands at its own unigram + boost.
        assert!((by("A:") - (-0.4)).abs() < 1e-9);
        assert!((by("~I") - (-1.6)).abs() < 1e-9);
    }

    #[test]
    fn infers_joined_phrase_unigrams_from_bigrams_above_best_split() {
        use crate::types::BigramRecord;

        let records = vec![BigramRecord {
            qstring: "p= ;:^l".to_string(),
            previous: "清".to_string(),
            current: "乾淨".to_string(),
            probability: -1.12,
        }];
        let existing_phrases = HashSet::new();
        let qstring_weights = HashMap::from([
            ("p=".to_string(), -1.163153),
            (";:^l".to_string(), -0.807221),
        ]);
        let phrase_weights = HashMap::from([("清".to_string(), -1.163174)]);

        let joined = joined_phrase_records_from_bigrams(
            &records,
            &existing_phrases,
            &qstring_weights,
            &phrase_weights,
            7,
            CHIAKI_WEB_OVERLAY_SOURCE_ID,
        );

        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].qstring, "p=;:^l");
        assert_eq!(joined[0].phrase, "清乾淨");
        assert_eq!(joined[0].weight, -1.960374);
        assert_eq!(
            joined[0].tags,
            "unigram,chiaki-web-overlay,bigram-joined-phrase"
        );
    }

    #[test]
    fn skips_joined_phrase_unigrams_when_phrase_already_exists() {
        use crate::types::BigramRecord;

        let records = vec![BigramRecord {
            qstring: "M1 ;:^l".to_string(),
            previous: "擦".to_string(),
            current: "乾淨".to_string(),
            probability: -0.1,
        }];
        let existing_phrases = HashSet::from(["擦乾淨".to_string()]);
        let qstring_weights =
            HashMap::from([("M1".to_string(), -1.1), (";:^l".to_string(), -0.807221)]);
        let phrase_weights = HashMap::from([("擦".to_string(), -1.11)]);

        let joined = joined_phrase_records_from_bigrams(
            &records,
            &existing_phrases,
            &qstring_weights,
            &phrase_weights,
            7,
            CHIAKI_WEB_OVERLAY_SOURCE_ID,
        );

        assert!(joined.is_empty());
    }

    #[test]
    fn skips_joined_phrase_unigrams_for_contextual_multiword_prefixes() {
        use crate::types::BigramRecord;

        let records = vec![BigramRecord {
            qstring: "CE^: p=".to_string(),
            previous: "臺灣".to_string(),
            current: "清".to_string(),
            probability: -1.09,
        }];
        let existing_phrases = HashSet::new();
        let qstring_weights =
            HashMap::from([("CE^:".to_string(), -1.0), ("p=".to_string(), -1.163153)]);
        let phrase_weights = HashMap::from([("清".to_string(), -1.163174)]);

        let joined = joined_phrase_records_from_bigrams(
            &records,
            &existing_phrases,
            &qstring_weights,
            &phrase_weights,
            7,
            CHIAKI_WEB_OVERLAY_SOURCE_ID,
        );

        assert!(joined.is_empty());
    }

    #[test]
    fn parses_bigram_overlay_boundary_rows() {
        let path = temp_file(
            "bigram-boundary-overlay",
            "# qstring\tprevious\tcurrent\tprobability\n! rq\t\t個\t-0.3\nrq $\t個\t\t-0.4\n! $\t\t\t-0.5\n",
        );
        let cfg = test_config();

        let (mut records, seen, skipped) = parse_bigram_overlay(&path, &cfg).unwrap();
        records.sort_by(|left, right| left.qstring.cmp(&right.qstring));

        assert_eq!(seen, 3);
        assert_eq!(skipped, 1);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].qstring, "! rq");
        assert_eq!(records[0].previous, "");
        assert_eq!(records[0].current, "個");
        assert_eq!(records[0].probability, -0.3);
        assert_eq!(records[1].qstring, "rq $");
        assert_eq!(records[1].previous, "個");
        assert_eq!(records[1].current, "");
        assert_eq!(records[1].probability, -0.4);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn parses_variant_demotion_rows() {
        let path = temp_file(
            "variant-demotions",
            "# phrase\tmax_weight\ttags\n个\t-3.6\topencc-variant-policy,simplified-form\n",
        );

        let (records, seen, skipped) = parse_variant_demotions(&path).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phrase, "个");
        assert_eq!(records[0].max_weight, -3.6);
        assert_eq!(
            records[0].tags,
            "unigram,opencc-variant-policy,simplified-form"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn parses_multi_char_fragment_demotion_rows() {
        // Unlike variant demotions (single-char only), fragment caps are 2+ chars.
        let path = temp_file(
            "fragment-demotions",
            "# phrase\tmax_weight\ttags\n會比\t-1.80706\tchiaki-fragment-denylist,fragment-demote\n單\t-2.0\tchiaki-fragment-denylist,fragment-demote\n",
        );

        let (records, seen, skipped) = parse_fragment_demotions(&path).unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 1, "single-character rows are rejected");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phrase, "會比");
        assert_eq!(records[0].max_weight, -1.80706);
        assert_eq!(
            records[0].tags,
            "unigram,chiaki-fragment-denylist,fragment-demote"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn applies_smooth_phrase_segment_bonus_only_to_multi_syllable_rows() {
        let max_score = 327_781;
        let single = libchewing_weight(507, max_score, 1);
        let phrase = libchewing_weight(507, max_score, 2);

        assert!(phrase > single);
        assert!(phrase < single + LIBCHEWING_PHRASE_SEGMENT_BONUS);
    }

    #[test]
    fn keeps_already_strong_phrases_on_original_scale() {
        let max_score = 327_781;
        let single = libchewing_weight(max_score, max_score, 1);
        let phrase = libchewing_weight(max_score, max_score, 2);

        assert_eq!(phrase, single);
        assert!(phrase > LIBCHEWING_PHRASE_SEGMENT_BONUS_THRESHOLD);
    }

    #[test]
    fn keeps_libchewing_phrase_frequency_order_across_bonus_threshold() {
        let max_score = 327_781;
        let publication = libchewing_weight(23_407, max_score, 2);
        let first_edition = libchewing_weight(7_943, max_score, 2);

        assert!(
            publication > first_edition,
            "a lower-frequency phrase should not jump ahead by crossing the segment bonus threshold"
        );
        assert_eq!(publication, -0.738365);
        assert_eq!(first_edition, -0.812776);
    }

    #[test]
    fn promotes_weak_character_reading_with_strong_phrase_evidence() {
        let evidence = vec![
            (
                "\\_".to_string(),
                "數".to_string(),
                -3.094452,
                -0.409824,
                14,
            ),
            ("\\_".to_string(), "数".to_string(), -3.094452, -3.094452, 0),
            ("m0".to_string(), "書".to_string(), -0.929843, -0.5, 6),
        ];

        let records = phrase_evidence_character_records(&evidence);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "\\_");
        assert_eq!(records[0].phrase, "數");
        assert_eq!(records[0].weight, -1.409824);
        assert_eq!(
            records[0].tags,
            "unigram,libchewing-data,character-phrase-evidence"
        );
    }

    #[test]
    fn post_supplement_phrase_evidence_promotes_single_strong_head_phrase() {
        let evidence = vec![
            ("rA".to_string(), "脖".to_string(), -2.465357, -1.071776, 1),
            ("=_".to_string(), "栃".to_string(), -3.350058, -0.5, 1),
            ("m0".to_string(), "書".to_string(), -0.929843, -0.5, 6),
        ];

        let records = post_supplement_phrase_evidence_character_records(&evidence);

        assert_eq!(records.len(), 2);
        let neck = records
            .iter()
            .find(|record| record.phrase == "脖")
            .expect("脖 should be raised by 脖子");
        assert_eq!(neck.qstring, "rA");
        assert_eq!(neck.weight, -1.571776);
        assert_eq!(
            neck.tags,
            "unigram,generated-character-phrase-evidence,post-supplement,character-phrase-evidence"
        );
        let tochigi = records
            .iter()
            .find(|record| record.phrase == "栃")
            .expect("栃 should be capped instead of inheriting the whole 栃木 weight");
        assert_eq!(tochigi.weight, -1.55);
    }

    #[test]
    fn promotes_existing_phrases_above_best_split_path() {
        let existing = vec![
            ("=@~l".to_string(), "不用".to_string(), -0.581775),
            ("5J".to_string(), "前".to_string(), -1.329531),
            ("5J".to_string(), "錢".to_string(), -1.329531),
            ("=@~l5J".to_string(), "不用錢".to_string(), -2.131511),
            ("R0".to_string(), "機".to_string(), -0.931841),
            (":1".to_string(), "八".to_string(), -0.95425),
            ("R0:1".to_string(), "雞巴".to_string(), -1.971742),
        ];
        let qstring_weights = HashMap::from([
            ("=@~l".to_string(), -0.581775),
            ("5J".to_string(), -1.329531),
            ("R0".to_string(), -0.931841),
            (":1".to_string(), -0.95425),
        ]);

        let records = phrase_split_rerank_records(&existing, &qstring_weights);
        let free = records
            .iter()
            .find(|record| record.phrase == "不用錢")
            .expect("不用錢 should be raised above 不用+錢");
        let vulgar = records
            .iter()
            .find(|record| record.phrase == "雞巴")
            .expect("雞巴 should be raised above 機+八");

        assert_eq!(free.weight, -1.901306);
        assert_eq!(vulgar.weight, -1.876091);
        assert!(free.weight > -0.581775 + -1.329531);
        assert!(vulgar.weight > -0.931841 + -0.95425);
        assert_eq!(
            free.tags,
            "unigram,chiaki-modern-overlay,generated,phrase-split-rerank"
        );
    }

    #[test]
    fn keeps_far_weaker_phrases_below_split_path() {
        let existing = vec![
            ("?]A_".to_string(), "統計".to_string(), -0.341542),
            ("C_?]".to_string(), "系統".to_string(), -0.465907),
            ("?]A_C_?]".to_string(), "統計系統".to_string(), -2.654999),
        ];
        let qstring_weights = HashMap::from([
            ("?]A_".to_string(), -0.341542),
            ("C_?]".to_string(), -0.465907),
        ]);

        let records = phrase_split_rerank_records(&existing, &qstring_weights);

        assert!(
            records.is_empty(),
            "a phrase far below its split path should not be boosted"
        );
    }

    #[test]
    fn overrides_non_final_di_place_reading_in_rime_essay() {
        let path = temp_file("rime-di-place", "地圖\t500\n各地\t500\n");
        let cfg = test_config();
        // The seed lexicon's primary reading for 地 is the ˙ㄉㄜ (de) artifact `nq`.
        let char_readings = HashMap::from([
            ("地".to_string(), "nq".to_string()),
            ("圖".to_string(), "B@".to_string()),
            ("各".to_string(), "cb".to_string()),
        ]);
        let existing_phrases = HashSet::new();
        let existing_qstring_weights = HashMap::new();
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, _seen, _skipped) = parse_rime_essay(
            &path,
            &cfg,
            &char_readings,
            &existing_phrases,
            &existing_qstring_weights,
            &normalization,
        )
        .unwrap();

        // Non-final 地 is forced to ㄉㄧˋ (`:_`), fixing the reading and removing
        // the collision with 的 (`nq`).
        let ditu = records
            .iter()
            .find(|record| record.phrase == "地圖")
            .expect("地圖 should be imported");
        assert_eq!(ditu.qstring, ":_B@");

        // Final 地 keeps the primary reading, where the adverbial marker lives.
        let gedi = records
            .iter()
            .find(|record| record.phrase == "各地")
            .expect("各地 should be imported");
        assert_eq!(gedi.qstring, "cbnq");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_weak_rime_supplemental_phrase_below_existing_split_path() {
        let path = temp_file("rime-split-rerank", "趁現在\t280\n因爲\t474154\n");
        let cfg = test_config();
        let char_readings = HashMap::from([
            ("趁".to_string(), ":j".to_string()),
            ("現".to_string(), "Ei".to_string()),
            ("在".to_string(), "_d".to_string()),
            ("因".to_string(), "Q;".to_string()),
            ("爲".to_string(), "2f".to_string()),
        ]);
        let existing_phrases = HashSet::new();
        let existing_qstring_weights = HashMap::from([
            (":j".to_string(), -1.698951),
            ("Ei_d".to_string(), -0.265419),
        ]);
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) = parse_rime_essay(
            &path,
            &cfg,
            &char_readings,
            &existing_phrases,
            &existing_qstring_weights,
            &normalization,
        )
        .unwrap();
        let take_now = records
            .iter()
            .find(|record| record.phrase == "趁現在")
            .expect("趁現在 should be imported");

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        assert!(take_now.weight < -1.698951 + -0.265419);
        assert_eq!(take_now.weight, -2.051873);
        assert_eq!(
            take_now.tags,
            "unigram,rime-essay,supplemental,split-rerank"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_low_confidence_rime_split_rerank_on_original_scale() {
        let path = temp_file("rime-split-rerank-cap", "統計系統\t46\n因爲\t474154\n");
        let cfg = test_config();
        let char_readings = HashMap::from([
            ("統".to_string(), "?]".to_string()),
            ("計".to_string(), "A_".to_string()),
            ("系".to_string(), "C_".to_string()),
            ("因".to_string(), "Q;".to_string()),
            ("爲".to_string(), "2f".to_string()),
        ]);
        let existing_phrases = HashSet::new();
        let existing_qstring_weights = HashMap::from([
            ("?]A_".to_string(), -0.341542),
            ("C_?]".to_string(), -0.465907),
        ]);
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, _seen, _skipped) = parse_rime_essay(
            &path,
            &cfg,
            &char_readings,
            &existing_phrases,
            &existing_qstring_weights,
            &normalization,
        )
        .unwrap();
        let statistics_system = records
            .iter()
            .find(|record| record.phrase == "統計系統")
            .expect("統計系統 should be imported");

        assert_eq!(statistics_system.weight, -2.654999);
        assert!(statistics_system.weight < -1.35);
        assert_eq!(statistics_system.tags, "unigram,rime-essay,supplemental");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn bounds_rime_split_rerank_without_flattening_rime_order() {
        let qstring_weights =
            HashMap::from([("nq".to_string(), -0.579543), ("0_".to_string(), -0.531528)]);

        let strong = rime_split_rerank_weight(-1.80, "nq0_", 2, &qstring_weights);
        let weak = rime_split_rerank_weight(-2.20, "nq0_", 2, &qstring_weights);

        assert_eq!(strong, round6(-1.80 + RIME_SPLIT_RERANK_MAX_BOOST));
        assert_eq!(weak, -2.20);
        assert!(strong > weak);
    }

    #[test]
    fn uses_rime_evidence_to_break_overlapping_split_ties() {
        let qstring_weights = HashMap::from([
            ("FM".to_string(), -0.736109),
            ("ec".to_string(), -1.482082),
            ("0_".to_string(), -0.531528),
        ]);

        let underworld = rime_split_rerank_weight(-2.321057, "FMec", 2, &qstring_weights);
        let ride_momentum = rime_split_rerank_weight(-2.352670, "ec0_", 2, &qstring_weights);

        assert_eq!(underworld, -2.193938);
        assert_eq!(ride_momentum, -2.00267);
        assert!(underworld + -0.531528 > -0.736109 + ride_momentum);
    }

    #[test]
    fn applies_conversion_rules_to_rime_supplemental_phrases() {
        let path = temp_file("rime-conversion-supplemental", "喫壞\t539\n因爲\t474154\n");
        let cfg = test_config();
        let char_readings = HashMap::from([
            ("吃".to_string(), "@0".to_string()),
            ("壞".to_string(), "4e".to_string()),
            ("因".to_string(), "Q;".to_string()),
            ("爲".to_string(), "2f".to_string()),
        ]);
        let existing_phrases = HashSet::new();
        let existing_qstring_weights = HashMap::new();
        let conversion_rules = vec![ConversionRule {
            from: "喫".to_string(),
            to: "吃".to_string(),
            tags: "rime-conversion,modern-zh-tw".to_string(),
        }];
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) = parse_rime_essay(
            &path,
            &cfg,
            &char_readings,
            &existing_phrases,
            &existing_qstring_weights,
            &normalization,
        )
        .unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        let converted = records
            .iter()
            .find(|record| record.phrase == "吃壞")
            .expect("喫壞 should import as 吃壞");
        assert_eq!(converted.qstring, "@04e");
        assert!(records.iter().all(|record| record.phrase != "喫壞"));
        assert_eq!(
            converted.tags,
            "unigram,rime-essay,supplemental,conversion-fix,rime-conversion,modern-zh-tw"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn applies_conversion_rules_to_rime_existing_reranks() {
        let path = temp_file(
            "rime-conversion-existing-rerank",
            "喫壞\t539\n就是\t664963\n",
        );
        let cfg = test_config();
        let existing = vec![("@04e".to_string(), "吃壞".to_string(), -3.2)];
        let existing_qstring_weights =
            HashMap::from([("@0".to_string(), -1.254153), ("4e".to_string(), -1.530062)]);
        let conversion_rules = vec![ConversionRule {
            from: "喫".to_string(),
            to: "吃".to_string(),
            tags: "rime-conversion,modern-zh-tw".to_string(),
        }];
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) = parse_rime_existing_phrase_reranks(
            &path,
            &cfg,
            &existing,
            &existing_qstring_weights,
            &normalization,
        )
        .unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "@04e");
        assert_eq!(records[0].phrase, "吃壞");
        assert_eq!(
            records[0].tags,
            "unigram,rime-essay,existing-rerank,conversion-fix"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn reranks_existing_same_qstring_candidates_with_rime_scores() {
        let path = temp_file("rime-overlap", "賄選\t531\n會選\t662\n選成\t429\n");
        let cfg = test_config();
        let existing = vec![
            ("=fBZ".to_string(), "賄選".to_string(), -0.885961),
            ("=fBZ".to_string(), "會選".to_string(), -1.215681),
            ("BZ=M".to_string(), "選成".to_string(), -1.640198),
        ];
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) =
            parse_rime_overlap_reranks(&path, &cfg, &existing, &normalization).unwrap();

        assert_eq!(seen, 3);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "=fBZ");
        assert_eq!(records[0].phrase, "會選");
        assert_eq!(records[0].weight, -0.885961 + RIME_OVERLAP_RERANK_MARGIN);
        assert_eq!(records[0].tags, "unigram,rime-essay,overlap-rerank");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn does_not_overtake_when_rime_scores_are_nearly_tied() {
        let path = temp_file("rime-overlap-near-tie", "同音\t589\n童音\t599\n");
        let cfg = test_config();
        let existing = vec![
            ("abcd".to_string(), "同音".to_string(), -1.436913),
            ("abcd".to_string(), "童音".to_string(), -2.876913),
        ];
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) =
            parse_rime_overlap_reranks(&path, &cfg, &existing, &normalization).unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        assert!(
            records.is_empty(),
            "a 1.7% rime-score gap should not overturn libchewing's much larger frequency gap"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn parses_conversion_rule_rows() {
        let path = temp_file(
            "rime-conversion-rules",
            "# from\tto\ttags\n喫\t吃\trime-conversion,modern-zh-tw\n羣\t群\trime-conversion,modern-zh-tw\n裏面\t裡面\trime-conversion,modern-zh-tw,phrase-preference\n",
        );

        let (records, seen, skipped) = parse_conversion_rules(&path).unwrap();

        assert_eq!(seen, 3);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].from, "喫");
        assert_eq!(records[0].to, "吃");
        assert_eq!(records[0].tags, "rime-conversion,modern-zh-tw");
        assert_eq!(records[1].from, "羣");
        assert_eq!(records[1].to, "群");
        assert_eq!(records[1].tags, "rime-conversion,modern-zh-tw");
        assert_eq!(records[2].from, "裏面");
        assert_eq!(records[2].to, "裡面");
        assert_eq!(
            records[2].tags,
            "rime-conversion,modern-zh-tw,phrase-preference"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn limits_overlap_rerank_boost_for_far_weaker_candidates() {
        let path = temp_file("rime-overlap-boost-limit", "回文\t171\n迴文\t525\n");
        let cfg = test_config();
        let existing = vec![
            ("}FGK".to_string(), "回文".to_string(), -1.062714),
            ("}FGK".to_string(), "迴文".to_string(), -2.302193),
        ];
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) =
            parse_rime_overlap_reranks(&path, &cfg, &existing, &normalization).unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "}FGK");
        assert_eq!(records[0].phrase, "迴文");
        assert_eq!(records[0].weight, -1.952193);
        assert!(records[0].weight < -1.062714);
        assert_eq!(records[0].tags, "unigram,rime-essay,overlap-rerank");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn does_not_overtake_when_overlap_rerank_would_need_too_much_boost() {
        let path = temp_file("rime-overlap-close-limit", "現成\t1560\n縣城\t3617\n");
        let cfg = test_config();
        let existing = vec![
            ("Ei=M".to_string(), "現成".to_string(), -1.128131),
            ("Ei=M".to_string(), "縣城".to_string(), -1.483416),
        ];
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) =
            parse_rime_overlap_reranks(&path, &cfg, &existing, &normalization).unwrap();

        assert_eq!(seen, 2);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "Ei=M");
        assert_eq!(records[0].phrase, "縣城");
        assert_eq!(records[0].weight, -1.133416);
        assert!(records[0].weight < -1.128131);
        assert_eq!(records[0].tags, "unigram,rime-essay,overlap-rerank");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn reranks_existing_weak_phrases_with_rime_scores() {
        let path = temp_file(
            "rime-existing-rerank",
            "網友\t16320\n回文\t171\n就是\t664963\n",
        );
        let cfg = test_config();
        let existing = vec![
            ("0\\NX".to_string(), "網友".to_string(), -2.3),
            ("}FGK".to_string(), "回文".to_string(), -1.062714),
        ];
        let existing_qstring_weights = HashMap::from([
            ("0\\".to_string(), -1.289465),
            ("NX".to_string(), -0.570839),
        ]);
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) = parse_rime_existing_phrase_reranks(
            &path,
            &cfg,
            &existing,
            &existing_qstring_weights,
            &normalization,
        )
        .unwrap();

        assert_eq!(seen, 3);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "0\\NX");
        assert_eq!(records[0].phrase, "網友");
        assert_eq!(records[0].weight, -1.828599);
        assert_eq!(records[0].tags, "unigram,rime-essay,existing-rerank");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_same_qstring_groups_with_strong_candidates_on_libchewing_order() {
        let path = temp_file(
            "rime-overlap-strong",
            "市立\t618\n視力\t3937\n示例\t3448\n事例\t1210\n勢利\t752\n勢力\t10221\n",
        );
        let cfg = test_config();
        let existing = vec![
            ("0_=_".to_string(), "市立".to_string(), -0.549893),
            ("0_=_".to_string(), "視力".to_string(), -0.549936),
            ("0_=_".to_string(), "勢利".to_string(), -0.549936),
            ("0_=_".to_string(), "勢力".to_string(), -0.549936),
            ("0_=_".to_string(), "示例".to_string(), -1.306103),
            ("0_=_".to_string(), "事例".to_string(), -1.306103),
        ];
        let conversion_rules = Vec::new();
        let normalization = RimeNormalization::without_opencc(&conversion_rules);

        let (records, seen, skipped) =
            parse_rime_overlap_reranks(&path, &cfg, &existing, &normalization).unwrap();

        assert_eq!(seen, 6);
        assert_eq!(skipped, 0);
        assert!(records.is_empty());

        let _ = fs::remove_file(path);
    }

    // The rerank reads the raw essay, so a variant the conversion policy rejects
    // would otherwise be reranked straight back above the form we chose: the
    // essay counts 臺 far more often than 台, which is exactly the opposite of
    // the policy. Its count has to land on the target instead.
    #[test]
    fn single_char_rerank_moves_rejected_variant_count_onto_its_target() {
        let path = temp_file(
            "single-char-homophone-rerank-conversion",
            "臺\t11268\n台\t900\n抬\t1000\n",
        );
        // 臺 is not in the lexicon on its own: the essay is where it comes from.
        let existing = vec![
            ("CE".to_string(), "台".to_string(), -0.918000),
            ("CE".to_string(), "抬".to_string(), -0.917000),
        ];
        let rules = vec![ConversionRule {
            from: "臺".to_string(),
            to: "台".to_string(),
            tags: "test".to_string(),
        }];

        // 臺's 11268 merges into 台's 900, clearing the ratio over 抬's 1000.
        let (records, _, _) =
            parse_single_char_homophone_reranks(&path, &existing, 5.0, &rules).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phrase, "台");

        // Without the rules 台 only has its own 900 and stays below 抬.
        let (bare, _, _) = parse_single_char_homophone_reranks(&path, &existing, 5.0, &[]).unwrap();
        assert!(bare.is_empty());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn reranks_single_char_homophones_when_rime_winner_is_confident() {
        let path = temp_file(
            "single-char-homophone-rerank",
            "進\t25597\n近\t15920\n盡\t5462\n勁\t3590\n禁\t2336\n浸\t1290\n",
        );
        let existing = vec![
            ("Lj".to_string(), "進".to_string(), -1.053670),
            ("Lj".to_string(), "勁".to_string(), -1.053657),
            ("Lj".to_string(), "近".to_string(), -1.053680),
            ("Df".to_string(), "的".to_string(), -0.1),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 5.0, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "Lj");
        assert_eq!(records[0].phrase, "進");
        assert_eq!(
            records[0].weight,
            round6(-1.053657 + SINGLE_CHAR_HOMOPHONE_RERANK_MARGIN)
        );
        assert_eq!(records[0].tags, "unigram,rime-essay,homophone-rerank");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_single_char_homophones_when_rime_advantage_is_too_small() {
        let path = temp_file(
            "single-char-homophone-rerank-ratio",
            "進\t17900\n勁\t3590\n",
        );
        let existing = vec![
            ("Lj".to_string(), "進".to_string(), -1.053670),
            ("Lj".to_string(), "勁".to_string(), -1.053657),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 5.0, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 1);
        assert!(records.is_empty());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn reranks_tied_single_char_homophones_with_rime_frequency() {
        let path = temp_file(
            "single-char-homophone-rerank-tie",
            "行\t39910\n型\t15224\n形\t9000\n刑\t3000\n",
        );
        let existing = vec![
            ("QM".to_string(), "型".to_string(), -0.902038),
            ("QM".to_string(), "行".to_string(), -0.902038),
            ("QM".to_string(), "形".to_string(), -0.902045),
            ("QM".to_string(), "刑".to_string(), -0.902045),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 2.5, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "QM");
        assert_eq!(records[0].phrase, "行");
        assert_eq!(
            records[0].weight,
            round6(-0.902038 + SINGLE_CHAR_HOMOPHONE_RERANK_MARGIN)
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn reranks_weak_character_reading_with_strong_phrase_evidence() {
        let path = temp_file(
            "single-char-homophone-rerank-phrase-evidence",
            "兩\t17606\n量\t12025\n亮\t5238\n輛\t2649\n晾\t1078\n諒\t773\n",
        );
        let existing = vec![
            ("Qk".to_string(), "亮".to_string(), -1.091185),
            ("Qk".to_string(), "晾".to_string(), -1.091200),
            ("Qk".to_string(), "輛".to_string(), -1.091200),
            ("Qk".to_string(), "兩".to_string(), -3.094452),
            ("Qk".to_string(), "量".to_string(), -3.094452),
            ("QkQY".to_string(), "量產".to_string(), -0.843159),
            ("QkRO".to_string(), "量子".to_string(), -1.128131),
            ("Qk_`".to_string(), "量化".to_string(), -1.076113),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 2.5, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].qstring, "Qk");
        assert_eq!(records[0].phrase, "量");
        assert_eq!(
            records[0].weight,
            round6(-1.091185 + SINGLE_CHAR_HOMOPHONE_RERANK_MARGIN)
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_polyphone_from_out_ranking_reading_group_top() {
        // 會 (mostly ㄏㄨㄟˋ) also reads ㄎㄨㄞˋ (會計); its aggregate essay
        // frequency must not out-rank 快 in the ㄎㄨㄞˋ (3e) group.
        let path = temp_file(
            "single-char-homophone-rerank-polyphone",
            "會\t209833\n快\t48871\n",
        );
        let existing = vec![
            ("3e".to_string(), "快".to_string(), -1.185045),
            ("3e".to_string(), "會".to_string(), -1.185060),
            // A second reading group marks 會 as a polyphone.
            ("=f".to_string(), "會".to_string(), -1.159084),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 2.5, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 1);
        assert!(records.is_empty());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_single_char_homophones_when_winner_has_weak_reading_evidence() {
        let path = temp_file(
            "single-char-homophone-rerank-reading-gap",
            "啊\t84662\n喔\t6253\n呵\t42\n",
        );
        let existing = vec![
            ("B2".to_string(), "啊".to_string(), -3.094452),
            ("B2".to_string(), "喔".to_string(), -1.109748),
            ("B2".to_string(), "呵".to_string(), -3.094452),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 2.5, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 1);
        assert!(records.is_empty());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn keeps_single_char_homophones_when_current_top_lacks_rime_frequency() {
        let path = temp_file(
            "single-char-homophone-rerank-missing-top",
            "進\t25597\n近\t15920\n",
        );
        let existing = vec![
            ("Lj".to_string(), "進".to_string(), -1.053670),
            ("Lj".to_string(), "勁".to_string(), -1.053657),
        ];

        let (records, seen, skipped) =
            parse_single_char_homophone_reranks(&path, &existing, 5.0, &[]).unwrap();

        assert_eq!(seen, 1);
        assert_eq!(skipped, 1);
        assert!(records.is_empty());

        let _ = fs::remove_file(path);
    }

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("chiakey-lexicon-{name}-{}.tsv", std::process::id()));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn caps_person_pronoun_variant_below_its_counterpart_final_weight() {
        let rows = vec![
            ("w[\\O".to_string(), "想你".to_string(), -1.632809),
            ("w[\\O".to_string(), "想妳".to_string(), -1.063396),
            ("gcgc\\O".to_string(), "謝謝你".to_string(), -0.955768),
            ("gcgc\\O".to_string(), "謝謝妳".to_string(), -0.655768),
            ("?1".to_string(), "他".to_string(), -0.663292),
            ("?1".to_string(), "她".to_string(), -0.663294),
            // No 你-counterpart present: must be skipped, not demoted.
            ("abcd".to_string(), "某妳".to_string(), -1.0),
        ];

        let (records, _seen, skipped) = generate_person_pronoun_variant_demotions(&rows);

        assert_eq!(skipped, 1);
        assert_eq!(records.len(), 3);
        let by_phrase: HashMap<_, _> = records
            .iter()
            .map(|record| (record.phrase.clone(), record))
            .collect();
        assert_eq!(by_phrase["想妳"].weight, -1.642809);
        assert_eq!(by_phrase["謝謝妳"].weight, -0.965768);
        assert_eq!(by_phrase["她"].weight, -0.673292);
        assert!(by_phrase["想妳"]
            .tags
            .contains("person-pronoun-counterpart"));
    }

    #[test]
    fn caps_variant_below_its_preferred_form_at_the_same_reading() {
        let rows = vec![
            ("89cf".to_string(), "週到".to_string(), -1.319),
            ("89cf".to_string(), "周到".to_string(), -1.372),
            ("KPFW".to_string(), "碼錶".to_string(), -0.5),
            ("KPFW".to_string(), "碼表".to_string(), -1.51194),
        ];
        let preferred = HashMap::from([
            ("週到".to_string(), "周到".to_string()),
            ("碼表".to_string(), "碼錶".to_string()),
        ]);

        let (records, _seen, skipped) = generate_variant_preference_demotions(&rows, &preferred);

        assert_eq!(skipped, 1);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phrase, "週到");
        assert_eq!(records[0].weight, -1.382);
    }

    #[test]
    fn floors_again_phrases_at_every_reading_and_caps_their_zai_twin() {
        let rows = vec![
            ("_d".to_string(), "再".to_string(), -0.89),
            ("]Zlq".to_string(), "怎麼".to_string(), -0.81),
            ("mRlq".to_string(), "怎麼".to_string(), -0.81),
            ("_d]Zlq".to_string(), "再怎麼".to_string(), -2.04),
            ("_dmRlq".to_string(), "在怎麼".to_string(), -0.5),
            ("_dmRk@".to_string(), "再怎麼".to_string(), -2.04),
            ("_d03".to_string(), "再說".to_string(), -0.94),
            ("03".to_string(), "說".to_string(), -0.6),
            ("Cf".to_string(), "說".to_string(), -1.59),
        ];
        let phrases = vec![
            vec!["再".to_string(), "怎麼".to_string()],
            vec!["再".to_string(), "說".to_string()],
            vec!["再".to_string(), "沒有讀音".to_string()],
        ];

        let (floors, caps, seen, skipped) = generate_again_phrase_policy(&rows, &phrases);

        // 再怎麼 at three readings and 再說 only at 說's top reading.
        assert_eq!((seen, skipped), (4, 1));
        let floored = floors
            .iter()
            .map(|r| (r.qstring.as_str(), r.phrase.as_str(), r.weight))
            .collect::<Vec<_>>();
        assert_eq!(
            floored,
            vec![
                ("_d]Zlq", "再怎麼", -1.0),
                ("_dmRk@", "再怎麼", -1.0),
                ("_dmRlq", "再怎麼", -1.0)
            ]
        );
        assert_eq!(caps.len(), 1);
        assert_eq!(
            (caps[0].qstring.as_str(), caps[0].weight),
            ("_dmRlq", -1.01)
        );
    }

    #[test]
    fn rejects_again_phrases_without_exactly_one_zai_or_duplicated() {
        let ok = temp_file("again-ok", "# parts\n下次\t再\n");
        assert_eq!(parse_again_phrases(&ok).unwrap(), vec![vec!["下次", "再"]]);
        let no_again = temp_file("again-none", "下次\t在\n");
        assert!(parse_again_phrases(&no_again).is_err());
        let single = temp_file("again-single", "再說\n");
        assert!(parse_again_phrases(&single).is_err());
        let duplicate = temp_file("again-dup", "再\t說\n再\t說\n");
        assert!(parse_again_phrases(&duplicate).is_err());
        let nested = temp_file("again-nested", "再\t再見\n");
        assert!(parse_again_phrases(&nested).is_err());
        for path in [ok, no_again, single, duplicate, nested] {
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn rejects_duplicate_or_malformed_variant_preferences() {
        let ok = temp_file("variant-ok", "# preferred\tvariant\n下週\t下周\n");
        assert_eq!(parse_variant_preferences(&ok).unwrap()["下周"], "下週");
        let duplicate = temp_file("variant-dup", "下週\t下周\n下礼\t下周\n");
        assert!(parse_variant_preferences(&duplicate).is_err());
        let malformed = temp_file("variant-bad", "下週\n");
        assert!(parse_variant_preferences(&malformed).is_err());
        let padded = temp_file("variant-pad", "下週 \t下周\n");
        assert!(parse_variant_preferences(&padded).is_err());
        let chained = temp_file("variant-chain", "週到\t周到\n周到\t週到\n");
        assert!(parse_variant_preferences(&chained).is_err());
        let preferred = HashMap::from([("下周".to_string(), "下週".to_string())]);
        let overlay = temp_file("variant-overlay", "L` 89\t下\t下周\t-0.75\n");
        assert!(reject_variant_bigram_rows(&overlay, &preferred).is_err());
        let clean = temp_file("variant-overlay-ok", "L` 89\t下\t下週\t-0.75\n");
        assert!(reject_variant_bigram_rows(&clean, &preferred).is_ok());
        for path in [ok, duplicate, malformed, padded, chained, overlay, clean] {
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn maps_pronoun_variants_to_person_radical() {
        assert_eq!(person_pronoun_counterpart("她們").as_deref(), Some("他們"));
        assert_eq!(person_pronoun_counterpart("其它").as_deref(), Some("其他"));
        assert_eq!(person_pronoun_counterpart("牠").as_deref(), Some("他"));
        assert_eq!(person_pronoun_counterpart("祂").as_deref(), Some("他"));
        assert_eq!(
            person_pronoun_counterpart("謝謝妳").as_deref(),
            Some("謝謝你")
        );
        assert_eq!(person_pronoun_counterpart("祢的").as_deref(), Some("你的"));
        assert_eq!(person_pronoun_counterpart("他們"), None);
    }

    #[test]
    fn skips_person_pronoun_variant_already_below_counterpart() {
        let rows = vec![
            ("w[\\O".to_string(), "想你".to_string(), -1.632809),
            ("w[\\O".to_string(), "想妳".to_string(), -5.0),
        ];

        let (records, _seen, skipped) = generate_person_pronoun_variant_demotions(&rows);

        assert_eq!(records.len(), 0);
        assert_eq!(skipped, 1);
    }

    fn pmi_fixture() -> (
        HashMap<String, Vec<String>>,
        HashMap<String, HashSet<String>>,
        HashMap<(String, String), f64>,
    ) {
        let mut by_word = HashMap::new();
        let mut by_reading: HashMap<String, HashSet<String>> = HashMap::new();
        let mut unigrams = HashMap::new();
        for (q, w, p) in [
            ("a", "甲", -2.0),
            ("b", "乙", -2.0),
            ("b", "丙", -3.0),
            ("ab", "甲丙", -4.0),
        ] {
            by_word
                .entry(w.to_string())
                .or_insert_with(Vec::new)
                .push(q.to_string());
            by_reading
                .entry(q.to_string())
                .or_default()
                .insert(w.to_string());
            unigrams.insert((w.to_string(), q.to_string()), p);
        }
        (by_word, by_reading, unigrams)
    }

    fn pmi_pair(previous: &str, current: &str, pmi: f64) -> PmiPair {
        PmiPair {
            previous: previous.to_string(),
            current: current.to_string(),
            pmi,
        }
    }

    fn bigram(q: &str, p: &str, c: &str, probability: f64) -> BigramRecord {
        BigramRecord {
            qstring: q.into(),
            previous: p.into(),
            current: c.into(),
            probability,
        }
    }

    #[test]
    fn pmi_bigrams_only_raise_existing_rows_and_respect_the_ceiling() {
        let (by_word, by_reading, unigrams) = pmi_fixture();
        let mut existing = HashMap::new();
        existing.insert(
            ("x b".to_string(), "丁".to_string(), "乙".to_string()),
            -1.0,
        );
        let mut by_word = by_word;
        by_word.insert("丁".to_string(), vec!["x".to_string()]);
        let plan = plan_pmi_bigrams(
            &[pmi_pair("丁", "乙", 1.0), pmi_pair("丁", "丙", 9.0)],
            &by_word,
            &by_reading,
            &unigrams,
            &existing,
            &[],
            10,
        );
        assert!(
            plan.raised.is_empty(),
            "-2 + 0.5 is below the existing -1.0"
        );
        assert_eq!(plan.added.len(), 1);
        assert_eq!(plan.added[0].probability, BIGRAM_PROB_CEILING);
    }

    #[test]
    fn pmi_bigrams_raise_existing_rows_up_to_a_reviewed_cap() {
        let (mut by_word, by_reading, unigrams) = pmi_fixture();
        by_word.insert("丁".to_string(), vec!["x".to_string()]);
        let key = ("x b".to_string(), "丁".to_string(), "乙".to_string());
        let mut existing = HashMap::new();
        existing.insert(key.clone(), -3.0);
        let pairs = [pmi_pair("丁", "乙", 1.0)];

        let plan = plan_pmi_bigrams(&pairs, &by_word, &by_reading, &unigrams, &existing, &[], 10);
        assert_eq!(plan.raised.len(), 1);
        assert_eq!(plan.raised[0].probability, -1.5);

        let manual = vec![bigram("x b", "丁", "丙", -2.0)];
        let plan = plan_pmi_bigrams(
            &pairs,
            &by_word,
            &by_reading,
            &unigrams,
            &existing,
            &manual,
            10,
        );
        assert_eq!(plan.raised[0].probability, -2.001);

        existing.insert(key, -2.5);
        let manual = vec![bigram("x b", "丁", "丙", -2.5)];
        let plan = plan_pmi_bigrams(
            &pairs,
            &by_word,
            &by_reading,
            &unigrams,
            &existing,
            &manual,
            10,
        );
        assert!(
            plan.raised.is_empty(),
            "a cap below the old score never lowers it"
        );
    }

    #[test]
    fn pmi_bigrams_stay_below_reviewed_rows_in_the_same_context() {
        let (by_word, by_reading, unigrams) = pmi_fixture();
        let mut by_word = by_word;
        by_word.insert("丁".to_string(), vec!["x".to_string()]);
        let manual = vec![bigram("x b", "丁", "丙", -1.5)];
        let plan = plan_pmi_bigrams(
            &[pmi_pair("丁", "乙", 2.0), pmi_pair("丁", "丙", 4.0)],
            &by_word,
            &by_reading,
            &unigrams,
            &HashMap::new(),
            &manual,
            10,
        );
        assert_eq!(
            plan.added.len(),
            1,
            "the reviewed key itself is left to its overlay"
        );
        assert_eq!(plan.added[0].current, "乙");
        assert!(plan.added[0].probability < -1.5);
    }

    #[test]
    fn pmi_bigrams_skip_splits_that_spell_another_lexicon_word() {
        let (by_word, by_reading, unigrams) = pmi_fixture();
        let plan = plan_pmi_bigrams(
            &[pmi_pair("甲", "乙", 1.0), pmi_pair("甲", "丙", 1.0)],
            &by_word,
            &by_reading,
            &unigrams,
            &HashMap::new(),
            &[],
            10,
        );
        assert_eq!(
            plan.added.len(),
            1,
            "甲乙 would outvote 甲丙 at the same reading"
        );
        assert_eq!(plan.added[0].current, "丙");

        let plan = plan_pmi_bigrams(
            &[pmi_pair("乙", "甲", 1.0), pmi_pair("丙", "甲", 1.0)],
            &by_word,
            &by_reading,
            &unigrams,
            &HashMap::new(),
            &[],
            1,
        );
        assert_eq!(plan.added.len(), 1, "new rows stop at the budget");
        assert_eq!(plan.added[0].previous, "乙");
    }

    fn test_config() -> Config {
        Config {
            root: PathBuf::new(),
            boneyard_db: PathBuf::new(),
            release_version: "test".to_string(),
            language_model_version: "test".to_string(),
            minimum_app_version: "test".to_string(),
            generated_at: "2026-06-23T00:00:00Z".to_string(),
            release_base_url: "https://example.invalid".to_string(),
            max_phrase_codepoints: 7,
            rime_essay_min_score: 40,
            opencc_binary: PathBuf::from("opencc"),
            opencc_t2tw_config: PathBuf::from("t2tw.json"),
            synthetic_bigram_boost: 0.0,
            commonvoice_bigram_boost: 0.0,
            tw_ly_transcript_bigram_boost: 0.0,
            chiaki_tw_homophone_bigram_boost: 0.0,
            homophone_rerank_min_ratio: 5.0,
            dist_dir: PathBuf::new(),
            normalized_path: PathBuf::new(),
            manifest_path: PathBuf::new(),
        }
    }
}

fn parse_i64(value: impl AsRef<str>) -> Option<i64> {
    value.as_ref().trim().parse().ok()
}
