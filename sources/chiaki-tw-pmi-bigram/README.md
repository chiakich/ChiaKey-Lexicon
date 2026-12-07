# 千秋製台灣詞對 PMI bigram 分數

## 來源代號

`chiaki-tw-pmi-bigram`

## 資料層

專案詞庫

## 用途與定位

本來源收錄詞對的 PMI（pointwise mutual information）分數，用來在 release 時調整 bigram 權重：

- 把既有 bigram 列的分數拉高到語料顯示的強度；
- 再補上一批語料中最常見、但其他來源都沒有收的詞對。

詞對計數來自 `chiaki-tw-homophone-bigram` 管線的同一份語料：政府機關新聞發布、立法院公報詢答逐字稿、PTT、Plurk 公開貼文與正體中文維基百科條文。不同之處在於本來源不套用「後詞在常用讀音上輸給同音對手」的篩選，只看詞對本身的關聯強度。

這一層只用現有的 `bigrams` 表與現有欄位語意（schema 1），引擎沿用既有的 `max(unigram, bigram)` 取分方式。舊版 app 不需任何改動就能讀取。

本專案只散布最終的詞對分數，原始文本、計數表與中間語料都不納入。

## 檔案與格式

`pmi.tsv`：

```text
previous<TAB>current<TAB>pmi
```

- `pmi = log10(P(current | previous) / P(current))`，只收 `pmi > 0` 的詞對。
- 條件機率採 interpolated absolute discounting（D = 0.75），低階分布為 unigram 頻率。
- 只計算出現 2 次以上的詞對。
- 列的順序就是匯入的優先順序：依 `count × pmi` 由大到小，同分再依 `previous`、`current` 排序。

檔案不含讀音。讀音在 release 時從最終的 `unigrams` 表展開，所以詞庫讀音更新後，已收錄的詞對會自動套用新讀音，不必重新產生。

但產生器在建置時也會依當時的讀音篩選詞對（〈Release 匯入規則〉第 4 點的「不拆整詞」，以及〈產生方式〉的新詞對名額）。讀音變動若讓先前被排除的詞對變得可用，這些詞對不在檔案裡，仍須重新產生本檔才會收入。

`pmi.tsv` 是 release 的必要輸入，跟 `chiaki-tw-homophone-bigram/bigrams.tsv` 一樣；缺檔時 release 會在匯入這一層時報錯中止。

## Release 匯入規則

匯入位置在 `chiaki-tw-homophone-bigram` 之後、`chiaki-web-overlay` 之前（`src/release.rs` 的 `import_chiaki_tw_pmi_bigrams`）。manifest priority 為 `313`。

每組詞對依 `previous`、`current` 的所有讀音組合展開成 bigram 列，分數為：

```text
min(unigram(current @ 該讀音) + 0.5 × pmi, -0.05)
```

`-0.05` 是 release 其他校正 bigram 共用的上限 `BIGRAM_PROB_CEILING`。

對每一列：

1. **既有列只拉高，不降低**：表裡已有同一個 `(qstring, previous, current)` 時，新分數較高才更新。
2. **新列有名額上限**：沒有既有列時新增，最多新增 `PMI_BIGRAM_NEW_ROWS`（400,000）列，依檔案順序先到先得。
3. **人工審查列優先**：`chiaki-web-overlay` 與 `chiaki-modern-overlay` 的 bigram 列不受本層影響。
   - 同一個 key 不拉高也不新增，交給 overlay 稍後覆寫。
   - 同一個 `(qstring, previous)` 底下若有人工列，本層的分數會壓在其中最低那列減 0.001 以下，所以永遠排不到人工列前面。
   - 這條規則在 release 時才套用，之後新增的人工列也會自動受保護。
4. **不拆整詞**：若 `previous` 與 `current` 讀音相連後，正好是詞庫裡另一個詞的讀音，這一列就不產生。語料斷詞時整詞不會留下詞對，若放行，拆開的組合會靠 bigram 贏過整詞。

## 產生方式

`pipeline/build_pmi.py` 讀取下列輸入：

- `pairs-all.tsv`：同音 bigram 管線的完整詞對計數，不在 repo 內。
- 一份已建好的 `ChiaKeySource.db`：用來取得讀音。
- 在本層之前匯入的 bigram 檔：用來判斷哪些是既有列。

```bash
python3 -I sources/chiaki-tw-pmi-bigram/pipeline/build_pmi.py \
  --pairs PATH/TO/pairs-all.tsv \
  --lexicon dist/dev/ChiaKeySource-dev.db \
  --existing sources/chiaki-tw-homophone-bigram/bigrams.tsv \
             sources/openformosa-common-voice-25-zh-tw/bigrams.tsv \
  --out sources/chiaki-tw-pmi-bigram/pmi.tsv
```

輸出包含兩類詞對：

- 對得上既有列的詞對全部保留。
- 新詞對依序收入，直到展開後的新列達到 450,000 列。這比 release 的 400,000 名額多留一些餘量，給 release 時被保護規則濾掉的部分。

`--existing` 必須跟 release 實際匯入的檔案一致。換掉 `chiaki-tw-homophone-bigram/bigrams.tsv` 之後，要重新產生本檔。

## 2026-12-02 建置

語料與 `chiaki-tw-homophone-bigram` 2026-12-02 重建所用的九個檔案相同：共 123,077,883 個詞對 token，PMI > 0 的候選詞對有 9,337,273 組。

| 項目 | 數量 |
| --- | ---: |
| `pmi.tsv` 詞對 | 1,033,341 |
| release 拉高的既有列 | 687,346 |
| release 新增的列 | 400,000（其中 10 列之後被 `chiaki-unigram-exclusions` 移除） |
| bigrams 表總列數（前 → 後） | 822,904 → 1,222,894 |
| `ChiaKeySource-dev.db`（release 原樣輸出，未 VACUUM，10^6 bytes） | 102.9 MB → 126.2 MB |

如果同音 bigram 層改回 2026-12-02 之前的版本（401,041 列），重新產生的 `pmi.tsv` 為 644,868 組詞對：

- release 拉高 328,966 列，新增 400,000 列。
- bigrams 表為 401,041 → 801,032 列。
- DB 為 79.5 MB → 102.6 MB（同上單位）。

管線 `evaluate` 的 gate（total = ok + fixed − broken 的計分總和，越高越好）：

| 基底 | 測試集 | 加本層前 | 加本層後 | fixed / broken（後） |
| --- | --- | ---: | ---: | ---: |
| 2026-12-02 同音層 | ntpc-test | 7,519,278 | 7,587,810 | 569,465 / 46,330 |
| 2026-12-02 同音層 | ly-test | 3,773,070 | 3,779,552 | 143,000 / 23,285 |
| 2026-12-02 同音層 | ptt-gold5 | 3,969,767 | 3,991,548 | 199,401 / 30,354 |
| 2026-12-02 同音層 | line-dev | 297,799 | 298,541 | 9,153 / 2,055 |
| 舊同音層 | ntpc-test | 7,430,905 | 7,544,468 | 526,168 / 46,375 |
| 舊同音層 | ly-test | 3,743,773 | 3,764,154 | 127,343 / 23,026 |
| 舊同音層 | ptt-gold5 | 3,928,803 | 3,967,425 | 175,137 / 30,213 |
| 舊同音層 | line-dev | 295,670 | 297,000 | 7,623 / 2,066 |

四個測試集總分都上升，但 broken 也約增為兩倍：本層同時改動大量既有列，修好的多、改壞的也多。

## 限制

- 資料列由統計判準產生，未逐列人工複核；人工判斷請放進 `chiaki-web-overlay` 或 `chiaki-modern-overlay`，本層不會蓋過它們。
- 語料以新聞與公報為大宗，某段時期密集出現的時事詞對會比口語詞對強。
- 異體寫法在語料中的比例會直接反映在分數上。
- 新增列的名額以 `count × pmi` 排序，偏向高頻詞對。名額越大 DB 越大，收益則遞減。
