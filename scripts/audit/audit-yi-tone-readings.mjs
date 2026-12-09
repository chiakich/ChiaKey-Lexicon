#!/usr/bin/env node
// Lists 一 readings missing from existing words: the base ㄧ for words stored
// only in sandhi form, and the standard sandhi for words stored only as ㄧ.
// Users type both, so each word should accept both. Output is in
// reading-supplements.tsv format; release sets the weights.
//
// Usage:
//   node scripts/audit/audit-yi-tone-readings.mjs [--out FILE]

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const NORMALIZED_PATH =
  process.env.NORMALIZED_PATH ?? path.join(ROOT, "normalized/smart-mandarin.tsv");

const YI_LEVEL = "F0";
const YI_RISING = "u?";
const YI_FALLING = "5_";
const TAGS = "yi-sandhi-reading,yi-tone-coverage";

// Numbers, ordinals, dates and spelled digits keep ㄧ (第一, 一月, 一一〇).
const NUMERAL = /[〇零一二兩三四五六七八九十百千萬億第初]/u;
const KEEPS_LEVEL_AFTER = /[月號樓]/u;
// Same reason as the 不 audit: no supplement may open a 她/它 row.
const PRONOUNS = /[她它牠祂妳祢]/u;

// Tone index from the qstring order: 0 level, 1 rising, 2 dipping, 3 falling, 4 neutral.
function tone(syllable) {
  const order = syllable.codePointAt(0) - 48 + (syllable.codePointAt(1) - 48) * 79;
  return Math.floor(order / 1232);
}

function sandhiFor(next) {
  const t = tone(next);
  // A neutral syllable after 一 is almost always an originally falling one (個, 下).
  return t === 3 || t === 4 ? YI_RISING : YI_FALLING;
}

function main() {
  const args = process.argv.slice(2);
  let out = path.join(ROOT, "tmp/yi-tone-readings.tsv");
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === "--out") out = args[++i];
  }

  const exact = new Set();
  const rows = [];
  for (const line of fs.readFileSync(NORMALIZED_PATH, "utf8").split("\n")) {
    if (!line) continue;
    const [qstring, phrase] = line.split("\t");
    if (!qstring || !phrase) continue;
    exact.add(`${qstring}\t${phrase}`);
    if (phrase.includes("一")) rows.push([qstring, phrase]);
  }

  const supplements = new Set();
  for (const [qstring, phrase] of rows) {
    const characters = [...phrase];
    const syllables = qstring.match(/../g) ?? [];
    if (syllables.length !== characters.length || PRONOUNS.test(phrase)) continue;
    const variants = [[...syllables], [...syllables]];
    let changed = false;
    characters.forEach((character, index) => {
      if (character !== "一" || index + 1 >= characters.length) return;
      const previous = characters[index - 1] ?? "";
      const next = characters[index + 1];
      if (NUMERAL.test(previous) || NUMERAL.test(next) || KEEPS_LEVEL_AFTER.test(next)) return;
      const syllable = syllables[index];
      if (![YI_LEVEL, YI_RISING, YI_FALLING].includes(syllable)) return;
      variants[0][index] = YI_LEVEL;
      variants[1][index] = sandhiFor(syllables[index + 1]);
      changed = true;
    });
    if (!changed) continue;
    for (const variant of variants) {
      const key = `${variant.join("")}\t${phrase}`;
      if (!exact.has(key)) supplements.add(key);
    }
  }

  const body = [...supplements].sort().map((key) => `${key}\t${TAGS}`);
  fs.mkdirSync(path.dirname(out), { recursive: true });
  fs.writeFileSync(out, body.join("\n") + "\n", "utf8");
  console.error(`wrote ${body.length} rows to ${out}`);
}

main();
