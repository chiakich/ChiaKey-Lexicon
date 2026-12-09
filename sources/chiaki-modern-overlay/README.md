# ChiaKey 現代詞覆蓋層

## 來源代號

`chiaki-modern-overlay`

## 資料層

專案詞庫

## 用途與定位

此來源提供專案自有的 unigram 補充、精準覆蓋修正，以及長句走訪時的前後詞選字問題修正。

`unigrams.tsv` 收錄新增詞條與補充讀音；其中保留 `chiaki-synthetic-overlay` tag 的列，是已退役的合成語料層留下的來源資訊。`explicit.tsv` 是一般 unigram 校正的最終精準覆蓋層：它在 libchewing、Rime、web、OpenCC 與單字同音校正之後套用，因此可明確指定某個 qstring 的候選排序。其後唯一可再降低 unigram 權重的規則是 `chiaki-fragment-denylist`；片段安全上限優先於一般頻率或排序偏好。

## 檔案與格式

`unigrams.tsv`：

```text
qstring<TAB>phrase<TAB>weight<TAB>tags
```

用於新增缺詞或補充讀音。GitHub 的缺詞回報流程與 `add-unigram.mjs` 都會追加至此表。

`explicit.tsv`：

```text
qstring<TAB>phrase<TAB>weight<TAB>tags
```

所有覆蓋修正都必須綁定特定讀音、聲調或 KeyKey 內部 qstring，並寫入 `explicit.tsv`。此表只替換精確的 qstring/phrase 配對。

`bigrams.tsv`：

```text
qstring<TAB>previous<TAB>current<TAB>probability
```

此表用於修正「長句中兩個已存在詞的組合」選字，例如輸入 `天意難測` 時，若 walker 選成 `天意南側`，應加入 `天意 -> 難測` 的 bigram，而不是把整句當成缺詞。`qstring` 是 `previous` 的讀音 + 空白 + `current` 的讀音，`probability` 是 runtime bigram log-probability；人工修正常用接近 `-0.35` 到 `-0.80` 的值，越接近 0 越強。

`variant-preferences.tsv`：

```text
preferred<TAB>variant
```

逐詞列出「偏好寫法」與「異體寫法」，例如 `下週`／`下周`、`碼錶`／`碼表`、`周到`／`週到`。只列同一個詞的不同寫法；`表面`／`錶面`、`名表`／`名錶` 這類意思不同的詞不收。

release 時只在兩個詞共用同一個讀音（qstring）時套用：

- unigram：在所有 unigram 來源與政策之後，異體詞的權重壓到偏好詞減 0.01 以下。
- bigram：語料 bigram 層匯入後、人工 overlay 匯入前，異體詞當 `previous` 或 `current` 的列改寫成偏好詞；改寫後若與既有列重複，保留分數較高的那列。overlay 之後才匯入，所以碰撞時一律是人工列的值；web 與人工修正的 `bigrams.tsv` 若用了異體詞，release 會報錯中止。語料常寫異體（新聞用「下周」），改寫可以保留這些前後文，同時不讓它們把異體選出來。

同一個異體只能對應一個偏好詞，偏好詞也不能同時是異體；格式錯誤（含欄位前後空白）或重複時 release 會報錯中止。

`again-phrases.tsv`：

```text
part<TAB>part[<TAB>part...]
```

每列是一個「再」詞組拆成詞，必須剛好有一個部分是 `再`，例如 `再<TAB>怎麼`、`下次<TAB>再`。拆開是為了取得每個部分的所有讀音（`怎麼` 有多個讀音），組合後每個讀音都套用。

release 時在所有 unigram 政策之後套用：

- 詞組權重低於 -1.0 時拉到 -1.0；詞庫沒有的讀音組合直接新增。
- 同讀音的「在」版本（例如 `在怎麼`）壓到詞組權重減 0.01 以下。

只收「在」讀不通的用法。`再等`（他在等車）、`再一次`（在一次比賽中）、`再這樣`／`再這麼`（在這樣的天氣裡）、`再多`、`再確認` 會蓋掉常見的「在」，因此不收。格式錯誤或重複時 release 會報錯中止。

`reading-supplements.tsv`：

```text
qstring<TAB>phrase<TAB>tags
```

補充「詞庫裡已有這個詞，但缺某個合法讀音」的情況——不限來源，libchewing、rime-essay猜測、任何一層都適用。讀音直接以 qstring 記錄（跟 `unigrams.tsv`／`explicit.tsv` 同一套編碼），由產生此表的腳本一次轉換好，不需要在 release 時重新從注音推導；`tags` 欄位會併入最終列的 tags，保留這筆讀音的複核來源（例如 `moedict-reviewed`）。

一個詞若含破音字、且不同讀音都算正確用法（例如「教學」的 `ㄐㄧㄠˋ ㄒㄩㄝˊ` 是標準讀音，但詞庫裡 libchewing 原本只有 `ㄐㄧㄠ ㄒㄩㄝˊ`），可以寫多行、同一 `phrase` 對應多個`qstring`——兩種讀音都會可以打出這個詞。`reading_supplement_records`（`src/importers.rs`）**只會新增缺的讀音，不會動、也不會蓋掉既有讀音本身贏不贏**：如果原本錯的讀音目前是預設候選，套用後它還是預設候選，只是新讀音也變得同樣好打。

每一行套用時的權重規則：

- 若這個讀音的 qstring 目前**沒有**被其他詞佔用，權重採這個詞自己目前最高的權重（同一個詞、同一個使用頻率，只是多一個可以打出來的讀音）。
- 若這個讀音的 qstring 已經被其他詞佔用（兩個不同詞剛好同音撞碼），這一列的權重會被強制壓到略低於既有詞的權重（見 `READING_SUPPLEMENT_CONFLICT_MARGIN`），確保不會蓋過已經正確的那個詞，但使用者選字時仍能循環到這個候選。
- 若這個詞根本不在詞庫裡（來自任何來源），這一行會被跳過——這張表只補既有詞的讀音，不是新詞來源。

套用後的列會帶 `reading-supplements,supplemental-reading` tag，外加檔案內該行自己的 tags。

這張表帶 `moedict-reviewed` tag 的列重製自教育部《重編國語辭典修訂本》（透過 `g0v/moedict-data`，<https://github.com/g0v/moedict-data>，`dict-revised.json` 查閱、比對後產生）。教育部《重編國語辭典修訂本》採「創用CC－姓名標示－禁止改作 3.0 台灣」授權條款釋出（詳見<https://ti-wb.github.io/creativecommon-tw/index.html>），本授權允許重製、散布（含商業性利用），但不得改作；本表只逐一記錄讀音本身、未做任何修改或詮釋，屬授權允許的重製範圍。

> 中華民國教育部《重編國語辭典修訂本》採「創用CC-姓名標示-禁止改作 3.0 臺灣授權條款」釋出。

帶 `tw-usage-reading` tag 的列則是專案自己人工複核的台灣實際用法讀音，不是辭典收錄的讀音，屬本層自有資料（CC BY-NC 4.0）。

帶 `bu-tone-coverage` tag 的列補「不」的本調讀音。「不」在四聲前變調成 ㄅㄨˊ、在正反問句與補語結構中弱化成 ㄅㄨ˙，使用者多半打變調後的音，但也有人照辭典打本調 ㄅㄨˋ；兩種讀音都應能出字。語料統計只會記下變調後的讀音，於是「吃不下」只有 `=@`／`{n`、沒有 `L_`，`ㄔ ㄅㄨˋ ㄒㄧㄚˋ` 只能走「吃＋部下」。反方向的缺口（essay 來的詞只有本調）已由帶 `bu-sandhi-reading` tag 的 243 列補上。這批列由 `scripts/audit/audit-bu-tone-readings.mjs` 從詞庫機械列舉：含「不」且缺對應 `L_` 讀音的既有詞，把每個 `=@`／`{n` 音節換成 `L_` 當補充讀音。因為原讀音不會被動到，變調讀音仍然照舊可打。

帶 `yi-tone-coverage` tag 的列補「一」的讀音。「一」在四聲（與原為四聲的輕聲，如「個」）前變調成 ㄧˊ、在一二三聲前變調成 ㄧˋ，使用者有人打變調、有人照字打 ㄧ。語料與辭典來源常只收其中一種，例如「一個」原本沒有 ㄧˊ ㄍㄜˋ。這批列由 `scripts/audit/audit-yi-tone-readings.mjs` 從詞庫機械列舉：含「一」且後面還有字的既有詞，同時補上本調 ㄧ 與標準變調兩種讀音。數字、序數與日期（第一、一月、一一〇）一律保持 ㄧ，不產生變調列；含 她／它 等非人部代名詞的詞也不補。

這張表本身不隨這個檔案內嵌字典原文（釋義、例句等），只有讀音；release 匯入時也不會讀取moedict-data 本身。

`moedict-reviewed` 的列仍然是這張表的主力，每次 release 照常匯入；**功臣身退的是產生流程，不是資料**。`scripts/audit/audit-moedict-readings.mjs` 與`scripts/lexicon/generate-moedict-readings.mjs` 只保留作為當初產生過程的紀錄，**不要再重跑**：generator 會覆寫整份檔案，而這張表現在有 6,951 列不是 moedict 來的（`bu-tone-coverage`、`reviewed-reading`、`tw-usage-reading` 等），重跑會全部清掉。要調整 moedict 那批讀音，直接改這張表的對應列。

未來若加入其他複核來源（非 moedict），沿用同一份 `reading-supplements.tsv`，只要在 `tags`欄位標示清楚來源、並自備只追加不覆寫的產生腳本即可（見`scripts/audit/audit-bu-tone-readings.mjs`）。

## Release 匯入規則

- `unigrams.tsv`：匯入一般新增詞條與補充讀音。
- `explicit.tsv`：以明確 qstring 進行精準覆蓋。
- `explicit.tsv` 在所有一般 unigram 來源與排序校正後、fragment denylist 前匯入；它可覆蓋一般候選權重，但不得重新提高被判定為片段的詞組。
- `bigrams.tsv`：在統計來源 bigram 之後匯入，用於覆蓋長句選字修正。
- `reading-supplements.tsv`：在 `explicit.tsv` 之後、fragment denylist 之前匯入，此時詞庫已完整合併，才能正確判斷「這個詞是否已在詞庫」與「這個讀音是否已被別的詞佔用」。

帶有 `naer-frequency-review` tag 的列是以國教院《通用詞頻表》進行本機審查後的多字同音詞組排序調整。原始詞頻表與審查表在授權未確認前只供本機研究，不應隨公開 release 散布。

帶有 `variant-normalization` tag 的降權列處理「中國用字形壓過台灣正字形」的殘餘。整族轉換由 `chiaki-rime-conversion-policy` 在 Rime 匯入階段完成（例如 `賬 → 帳`），但 libchewing 與 boneyard 來的同形詞不走那條路徑，需要在這裡個別壓到對應正字形之下，例如 `付賬`（boneyard `−0.05`）壓到 `付帳` 之下、`爛賬` 壓到 `爛帳` 之下。

帶有 `rare-word-cap` 與 `compositional-cap` tag 的列處理「罕用詞靠詞長加分壓過逐字／拆詞路徑」。walker 的 `+1.0/音節` 讓任何兩字詞的有效分數比逐字路徑高 1.0，所以某些只在該讀音出現一次的冷僻詞（`吏胥`）或 essay 的組合式條目（`在討論`）會成為預設輸出，擋住使用者真正想打的字。降權門檻以有效分數反推：`cap = baseline − 0.30 − 1.0 × (字數 − 1)`，`baseline` 取最佳拆詞路徑與同長度對手兩者較高者。

帶有 `polyphone-reading-weight,vanguard-fixed-anchor` tag 的列是多音字單字讀音的權重修正：`reading-demote` 以外的列是升權（被壓低的讀音插回先鋒核心順位，其他字固定不動），帶 `reading-demote` 的列是降權（繼承整個字頻率的次要讀音，移到先鋒核心排在它前面的字之下，其他字同樣固定不動）。兩者都由先鋒核心順位決定位置，不憑感覺填數字；降權列由 `scripts/lexicon/demote-inherited-readings.py` 產生，升權列由 `scripts/lexicon/experiment-vanguard-precise.py` 產生。

帶有 `de-tone-policy` tag 的列實作「的／得／地 以聲調區分」的政策：ㄉㄜ˙（`nq`）第一候選為「的」、ㄉㄜˊ（`0C`）為「得」、ㄉㄧˋ（`:_`）為「地」，其餘同音字降到第一候選下方 0.05，交由使用者自行選字。libchewing 的單字頻率讓這三個位置的前幾名相差不到0.003（`nq` 三字甚至只差 1e-6），實際排序等於隨機；0.05 是讓預設排序確定的最小間距，不改變這些字相對於其他讀音候選的強度。

## 上游與授權

此層絕大部分為專案自有資料。

授權：CC BY-NC 4.0（Chiaki.C）

非商業與開源專案可於標示來源為 Chiaki.C 前提下使用；商業用途需另行取得授權。

授權全文見：`sources/chiaki-modern-overlay/LICENSE`

**例外：`reading-supplements.tsv`**。此表內容重製自教育部《重編國語辭典修訂本》，適用該辭典自己的「創用CC－姓名標示－禁止改作 3.0 台灣」授權條款，不是上述 CC BY-NC 4.0——教育部的授權條款本身允許重製與商業性利用，比 Chiaki.C 的一般授權更寬鬆，但要求姓名標示（教育部（終身教育司））且不得改作。散布這張表時請一併保留這項姓名標示。

## 驗證

此來源屬於 internal（專案詞庫或校正層）資料。

- release 流程不產生 `source-inventory.sha256`
- 不需要額外進行 inventory 驗證
