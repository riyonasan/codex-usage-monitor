# AIと調べるローカル統計

対象はこのPCだけ。収集方法と停止・削除は[統計DB仕様](statistics-schema.md)を参照。分析したい期間、使用した端末、別経路での並行利用、設定変更の有無を先に確認する。AIに依頼するときも、DBや生ログのアップロードは不要。読み取り専用で集計し、少数のセッション、日時、利用者を特定できる値は共有しない。仮名ID、秘密鍵、絶対パス、ログ行、プロンプト、ツール引数、認証ファイルは回答や添付から除く。

## 開き方

Windows の `%LOCALAPPDATA%\CodexUsage\stats.sqlite3` を探す。見つからない場合は収集の設定を確認し、空DBを作成しない。同じフォルダーにWALとSHMが存在し得る。稼働中のDBに `immutable=1` は使わない。ロック時は時間を置き、長い読み取りトランザクションは避ける。Python標準ライブラリの例を示す。

```python
import os, pathlib, sqlite3
path = pathlib.Path(os.environ["LOCALAPPDATA"]) / "CodexUsage" / "stats.sqlite3"
db = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=1)
db.execute("PRAGMA query_only=ON")
assert db.execute("PRAGMA user_version").fetchone() == (1,)
# db.execute(sql, {"account": account}) で必要な集計だけを取得し、終了時に db.close() する。
```

以下のSQLはSQLite用。アカウントをまたいで合算しない。直近のライブ取得に紐付いた1件を選ぶ例を示す。複数のアカウントを切り替えている場合は対象を確認し、仮名のBLOBは変数内だけで扱う。ライブ取得がないときは決め打ちしない。

```python
row = db.execute("""SELECT account FROM quota_observations
    WHERE source='live' AND minutes=10080 ORDER BY at_ms DESC LIMIT 1""").fetchone()
if not row or row[0] == bytes(16):
    raise ValueError("週次のアカウントが未確定です")
account = row[0]
```

### 日次の総出力と算入範囲

```sql
SELECT date(at_ms/1000,'unixepoch') AS day_utc,
       count(*) AS responses, count(DISTINCT thread) AS threads,
       sum(output) AS total_output,
       sum(CASE WHEN charge='Included' THEN output ELSE 0 END) AS confirmed,
       sum(CASE WHEN charge IN ('Included','Unknown') THEN output ELSE 0 END) AS inclusive,
       sum(CASE WHEN charge='Unknown' THEN output ELSE 0 END) AS unclassified,
       sum(CASE WHEN charge='Free' THEN output ELSE 0 END) AS free_output
FROM usage_events
WHERE account=:account AND conflict=0
GROUP BY day_utc ORDER BY day_utc;
```

日付はUTCで表示した。対象日の行がなければ観測不能。ChatGPT認証の確認できた自動承認レビューは無料で、通常の子エージェントは一律に無料とは扱わない。APIキーの応答は別枠。plan_echoは応答量と契約枠の照合材料で、認証の確定値ではない。区分不明を含めた値と除いた値を併記する。分岐前からの継承累計、旧形式の参考値、圧縮ファイルの複製を足さない。

### モデル構成とキャッシュ

```sql
WITH mix AS (
 SELECT model,effort,tier,persistent,
        count(*) AS responses,sum(output) AS out_tok,
        sum(CASE WHEN cached IS NOT NULL AND input IS NOT NULL THEN cached END) AS hit,
        sum(CASE WHEN cached IS NOT NULL THEN input END) AS known_input,
        sum(CASE WHEN cached IS NULL OR input IS NULL THEN 1 ELSE 0 END) AS missing
 FROM usage_events
 WHERE account=:account AND conflict=0 AND charge IN ('Included','Unknown')
 GROUP BY model,effort,tier,persistent
)
SELECT *, 1.0*out_tok/nullif(sum(out_tok) OVER (),0) AS output_share,
       1.0*hit/nullif(known_input,0) AS cache_fraction,
       known_input-hit AS uncached_input
FROM mix ORDER BY out_tok DESC;
```

キャッシュ入力は入力の内数、推論出力は出力の内数。書き込みは専用列だけを使う。キャッシュ率は合計同士の比。欠測があるグループでは既知分の率と明記する。モデルで絞っても共有枠の消費をそのモデルに割り当てない。

### ターンの速度・待ち時間とキャッシュの比較

```sql
WITH turns AS (
 SELECT thread,turn,
        CASE WHEN count(tier)=count(*) AND min(tier)=max(tier) THEN min(tier) END AS speed,
        sum(input) AS input, sum(cached) AS cached,
        count(*)-count(cached) AS missing_cache, count(*)-count(input) AS missing_input
 FROM usage_events
 WHERE account=:account AND conflict=0 AND turn IS NOT NULL
 GROUP BY thread,turn
), timing AS (
 SELECT thread,turn,max(duration_ms) AS elapsed_ms,max(ttft_ms) AS ttft_ms,
        max(kind='aborted') AS aborted
 FROM timings WHERE kind IN ('started','aborted','turn')
 GROUP BY thread,turn
)
SELECT speed,count(*) AS turns,count(ttft_ms) AS known_ttft,
       avg(ttft_ms) AS avg_ttft_ms,avg(elapsed_ms) AS avg_elapsed_ms,
       sum(coalesce(aborted,0)) AS aborted,count(*)-count(elapsed_ms) AS unfinished_or_missing,
       1.0*sum(CASE WHEN missing_cache+missing_input=0 THEN cached END) /
       nullif(sum(CASE WHEN missing_cache+missing_input=0 THEN input END),0) AS cache_fraction
FROM turns LEFT JOIN timing USING(thread,turn)
GROUP BY speed;
```

先にターン単位にまとめ、多対多の結合による水増しを防ぐ。速度設定は生成速度を示さない。TTFTは報告された初回トークンまでの時間で、画面表示時刻やサーバー内部の時間とは異なる。中断や欠測、複数処理の重なりを説明する。項目の延べ時間と区間の和集合を分け、空白をPersistentの休眠扱いしない。

### 品質と比較の注意

```sql
SELECT reason,sum(count) AS occurrences FROM gaps
WHERE account=:account OR account=zeroblob(16)
GROUP BY reason;
```

- 1pt刻みの端点2個を引いた差は、丸めだけでも約±1ptずれる。10ptなら概ね9〜11pt。下限が0以下の比率は出さない。別区間を合計するときは連続して共有する端点を相殺する。これは信頼区間ではない。
- 変更前後の同一契約・同一週次枠だけを対象にする。手元の出力と共有枠の消費の範囲を同じ時刻に揃える。日別の比率を単純平均しない。サーバーへの反映遅延、アーカイブの遅延到着、他のPCや通常Chat等の未観測消費はどちらの指標にも影響する。
- 分析時は期間・単位・分母・対象件数・欠測率・除外理由を併記する。小さい標本の変化や観測系列の差を、価格変更、課金ミス、キャッシュ有効期限の証拠とは扱わない。
