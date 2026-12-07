# Builds pmi.tsv from the homophone pipeline's word-pair counts (pairs-all.tsv).
# See ../README.md for the method; the corpus and pairs-all.tsv never enter the repo.
import argparse, collections, math, sqlite3, sys

ap = argparse.ArgumentParser()
ap.add_argument("--pairs", required=True, help="pairs-all.tsv: previous, current, count")
ap.add_argument("--lexicon", required=True, help="a built ChiaKeySource.db, for readings")
ap.add_argument("--existing", nargs="+", required=True, help="bigram TSVs imported before this source")
ap.add_argument("--out", required=True)
ap.add_argument("--mincount", type=int, default=2)
ap.add_argument("--discount", type=float, default=0.75)
ap.add_argument("--new-rows", type=int, default=450000)
a = ap.parse_args()
D = a.discount

def pairs():
    with open(a.pairs, encoding="utf-8") as f:
        for line in f:
            if line[0] == "#":
                continue
            p = line.rstrip("\n").split("\t")
            yield p[0], p[1], int(p[2])

tot = collections.Counter(); disc = collections.Counter(); right = collections.Counter(); N = 0
for v, w, c in pairs():
    tot[v] += c; disc[v] += max(c - D, 0.0); right[w] += c; N += c

db = sqlite3.connect(f"file:{a.lexicon}?mode=ro", uri=True)
readings = collections.defaultdict(list); at_reading = collections.defaultdict(set)
for q, w in db.execute(
        "select distinct qstring, current from unigrams where probability < 0 "
        "and qstring not like '\\_punctuation%' escape '\\' and qstring not like '\\_ctrl%' escape '\\'"):
    readings[w].append(q); at_reading[q].add(w)

existing_keys = set(); existing_pairs = set()
for path in a.existing:
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line[0] == "#" or not line.strip():
                continue
            q, v, w = line.rstrip("\n").split("\t")[:3]
            existing_keys.add((q, v, w)); existing_pairs.add((v, w))

def rows(v, w):
    # A pair whose joined reading spells a different lexicon word would split that word.
    for qv in readings[v]:
        for qw in readings[w]:
            if at_reading.get(qv + qw, set()) - {v + w}:
                continue
            yield f"{qv} {qw}"

cands = []
for v, w, c in pairs():
    if c < a.mincount or v not in readings or w not in readings:
        continue
    back = max(1.0 - disc[v] / tot[v], 1e-9)
    p = max(c - D, 0.0) / tot[v] + back * right[w] / N
    pmi = math.log10(p / (right[w] / N))
    if pmi > 0:
        cands.append((-c * pmi, v, w, pmi))
cands.sort()

kept = new_rows = 0
with open(a.out, "w", encoding="utf-8") as o:
    o.write("# previous\tcurrent\tpmi\n")
    for _, v, w, pmi in cands:
        fresh = 0 if new_rows >= a.new_rows else sum((q, v, w) not in existing_keys for q in rows(v, w))
        if (v, w) in existing_pairs or fresh:
            o.write(f"{v}\t{w}\t{pmi:.6f}\n"); kept += 1; new_rows += fresh
print(f"N={N} candidates={len(cands)} kept={kept} new_rows={new_rows}", file=sys.stderr)
