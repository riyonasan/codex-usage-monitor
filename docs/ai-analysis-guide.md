# AIと調べるローカル統計

対象はこのPCだけ。収集方法と停止・削除は[統計DB仕様](statistics-schema.md)を参照。分析したい期間、使用した端末、別経路での並行利用、設定変更の有無を先に確認する。AIに依頼するときも、DBや生ログのアップロードは不要。読み取り専用で集計し、少数のセッション、日時、利用者を特定できる値は共有しない。仮名ID、秘密鍵、絶対パス、ログ行、プロンプト、ツール引数、認証ファイルは回答や添付から除く。

## 開き方

Windows の `%LOCALAPPDATA%\CodexUsage\stats.sqlite3` を探す。見つからない場合は収集の設定を確認し、空DBを作成しない。同じフォルダーにWALとSHMが存在し得る。稼働中のDBに `immutable=1` は使わない。ロック時は時間を置き、長い読み取りトランザクションは避ける。Python標準ライブラリの例を示す。

```python
import os, pathlib, sqlite3
path = pathlib.Path(os.environ["LOCALAPPDATA"]) / "CodexUsage" / "stats.sqlite3"
db = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=1)
db.execute("PRAGMA query_only=ON")
assert db.execute("PRAGMA user_version").fetchone() == (2,)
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

### ウィジェットの実測燃費A・補正燃費Bを再現する

画面と同じ最新の計算を、読み取り専用で再現する。規則版4の `intervals` は採用した区間の記録で、再取り込みや削除で無効になる。現在の有効区間がないときは結果が0行になる。比較できない指数はNULLのままにする。時刻は計算時のものなので、保存された値を現在の表示と取り違えない。端点が2時間以上前、週次期限後、収集停止中、取り込み中の場合は画面の指数を使わない。

```sql
WITH ranges AS (
 SELECT i.*,
        (SELECT sum(u.output) FROM usage_events u
         WHERE u.account=i.account AND u.at_ms>i.start_ms AND u.at_ms<=i.end_ms
           AND u.conflict=0 AND (u.charge='Included' OR
               (i.include_unknown AND u.charge='Unknown'))) AS out_tok
 FROM intervals i WHERE i.account=:account AND i.rule=4
), actual AS (
 SELECT *, 1.0*out_tok/pt AS rate,(start_step+end_step)/2.0 AS err
 FROM ranges WHERE current AND valid
), overall AS (
 SELECT sum(out_tok) AS tokens,sum(pt) AS points,count(*) AS n
 FROM ranges WHERE NOT current AND valid
), selected AS (
 SELECT *,lag(end_ms) OVER(ORDER BY end_ms) AS prev_end
 FROM ranges WHERE NOT current AND similar
), baseline AS (
 SELECT sum(out_tok) AS tokens,sum(pt) AS points,count(*) AS n,
        count(DISTINCT date(end_ms/1000,'unixepoch')) AS days,
        sum((start_step+end_step)/2.0-
            CASE WHEN start_ms=prev_end THEN start_step ELSE 0 END) AS err
 FROM selected
)
SELECT a.rate AS tok_per_pt,
       100.0*a.rate*o.points/nullif(o.tokens,0) AS overall_index,
       CASE WHEN a.reason='Ready' AND b.n>=3 AND b.days>=2
            THEN 100.0*a.rate*b.points/nullif(b.tokens,0) END AS adjusted_index,
       a.start_ms,a.end_ms,a.pt,b.n,b.days,a.reason,
       1.0*a.out_tok/(a.pt+a.err) AS measured_low,
       1.0*a.out_tok/(a.pt-a.err) AS measured_high,
       CASE WHEN a.reason='Ready'
            THEN 100.0*a.out_tok/(a.pt+a.err)*(b.points-b.err)/nullif(b.tokens,0) END AS adjusted_low,
       CASE WHEN a.reason='Ready'
            THEN 100.0*a.out_tok/(a.pt-a.err)*(b.points+b.err)/nullif(b.tokens,0) END AS adjusted_high,
       o.n AS all_intervals
FROM actual a CROSS JOIN overall o CROSS JOIN baseline b;
```

- 実測燃費Aは最新の週次区間の出力/pt。5〜10pt未満は参考値。全体比の分母は `NOT current AND valid` の合計出力÷合計pt。補正燃費Bは `similar` の合計出力÷合計ptを100とした同条件比。Aの基準とBの基準は別々に集計する。両者の行を足し合わせない。
- 使用率の端点は最新の観測から逆順に初めて差が10pt以上になった点。分子は始点を含まず終点を含む。基準の探索範囲は「燃費の比較期間」で選んだ現在区間の開始前7日・14日・28日（既定28日）。1区間は同一周期の7日以内。標準の区切りで類似3区間・終了日2日（UTC）に届かなければ、すでに適合した標準区間を維持し、空いた範囲で不一致の終点を1段階前の観測へずらして探し直す。それでも不足するときだけ、条件を満たす全候補から、終了が早い順に重ならない区間を選び直す。終了日が1日に偏った場合は先頭2件と重ならない最新の候補を試す。3区間・2日以上を満たすときだけ置き換える。採用に使うのは構成と入力条件、品質のみ。燃費の値で比較相手を選ばない。
- モデル、推論強度、速度、Persistentを組み合わせ、出力構成比の差の絶対値の合計の半分が0.15以下で、現在10%以上の区分が過去にも存在すること。出力あたりの新規入力とキャッシュ入力はそれぞれ現在の0.67〜1.50倍。両方ゼロは一致、片方だけゼロは不一致。不明設定の出力が10%以上、入力内訳の欠測、競合、未同期、申告された外部並行利用がある区間はBに使わない。
- 区分不明を含む表示は参考値。認証を直接確認できない応答のうち、同じアカウント範囲・ターンで使用量と有効な枠が30秒以内に照合された通常応答は、比較の手掛かりに限り利用する。照合できない不明分と認証不明の自動承認レビューが対象出力の15%以上ならBを保留する。区分不明を除く設定では、すべての不明分をこの検査対象にする。無料と確認できた応答とAPIキーは常に除く。
- 規則版3以降では、連続する2回の直接取得が120秒以内に同じ週次枠で同じ使用率を示し、その間のログだけが一時的に低い場合、その孤立した値を区間の端点にしない。直接取得の低下や、取得間の欠測があるときはこの補正を行わない。原観測は残るため、使用率の生の差と区間の採用値が異なることがある。DBのスキーマ版は2のまま。
- `intervals` は選択中の比較期間に合わせて再計算される。比較日数自体はこの表には入らない。分析時に「Codex の統計」で選んだ日数と、切り替え後に更新されたホバーの期間・件数を確認する。別の期間のBを調べるときはメニューで切り替えてから再集計する。保存済みの類似区間を日付だけで絞り込むと、短い期間での追加探索を再現できない。
- `b.n` は類似区間数、`all_intervals` は全体比の基準区間数。10pt未満で比較前のときは類似区間数を解釈しない。`log_only` は少なくとも片方の端点がログ由来の区間に付く。後から到着したログで再計算されることがある。
- 例としてBが90なら、過去の類似条件より1ptあたりのローカル出力が10%少ない。丸め範囲に100が入る場合は差の方向を断定できない。範囲外でも未観測の消費や反映遅延は残る。Aの全体比だけが変わった場合は、まずモデル構成と入力比率を確認する。
