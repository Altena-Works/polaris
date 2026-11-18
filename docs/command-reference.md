# コマンドの役割と出力

2026-11-05時点のソースを基にした一覧。生成するhelp・ログ・エラーは英語で表示する。主な対象はmacOSの対話TUIとCLIである。

> [!NOTE]
> - 出力例の `<ID>`・`<path>`・数値は説明用であり、実際の実行結果ではない。
> - 表中の日本語は表示内容の説明であり、生成する実際の文言は英語である。
> - 設定や保存状態によって、確認画面やエラーが先に出る場合がある。

**目次**
- [入力する場所](#入力する場所)
- [TUIコマンド一覧](#tuiコマンド一覧)
- [シェルで使うCLI](#シェルで使うcli)
- [モデルが呼ぶツールと画面の読み方](#モデルが呼ぶツールと画面の読み方)
- [現在の提供状況で注意する点](#現在の提供状況で注意する点)
- [実装の参照先](#実装の参照先)

---

## 入力する場所

| 種類 | 入力例 | 動作 |
| --- | --- | --- |
| **シェルで実行するCLI** | `polaris doctor` | polarisの起動や、単独の管理操作を行う。 |
| **polaris内のTUIコマンド** | `/status` | 開いている会話や実行の状態を表示・変更する。 |
| **モデルに送る文章** | `このプログラムの構成を説明して` | モデルが応答し、必要に応じてツールを呼ぶ。 |
| **モデル内部のツール** | 画面に出る `read(...)` や `skill(...)` | モデルが選ぶ操作。スラッシュコマンドとして直接入力するものではない。 |

- **補完と選択**：TUIでは `/` で候補を出し、入力で絞り込み、`↑` `↓` と `Enter` で選ぶ。引数が必要な操作は、入力欄にコマンド全文を書く（例：`/login use <ID>` では、`<...>` を `/login list` に出た実際の登録IDへ置き換える）。
- **実行中（working）の入力**：実行中も補完を使える。コマンドと通常の文章は待ち行列へ入り、実行終了後に処理される。ただし、**秘密入力の操作は実行中には受け付けない**。

---

## TUIコマンド一覧

`/help`・`/` の候補・補完に載るコマンドは、次の15個である（この順で並ぶ）。

`/model` · `/new` · `/resume` · `/status` · `/diff` · `/permissions` · `/mcp` · `/login` · `/logout` · `/memory` · `/sync` · `/export` · `/init` · `/help` · `/quit`

- **別名（候補には出ない）**：`/exit` と `/q` は `/quit` の別名。`/new fork` は旧 `/fork`、`/login decider` は旧 `/decider` にあたる。
- **未登録・削除コマンドの扱い**：ここにない名前は、引数を付けても大文字で入力しても何も実行しない。削除した名前は、代わりの操作を1行で答える（詳細は[削除したTUIコマンド](#削除したtuiコマンド)を参照）。

### モデルと承認

| コマンド | 役割 | 主な出力・反映時期 |
| --- | --- | --- |
| `/model` | 次のターンで使うモデルを選ぶ。保存したモデルを選べず送信が止まった会話も、ここで選べば続けられる。選び終えると、その会話を行うproviderとモデルとして会話に記録する。 | `gpt-6-astra`、`gpt-6.2-astra`、`gpt-6.1-sol`、`gpt-6.2-sol`、`gpt-6.1-terra`、`gpt-6-luna`、`Local model` の選択画面。成功時 `model set to <model>`。 |
| `/permissions` | 起動時に許された範囲で承認方針を選ぶ。 | `Never` / `OnRequest` / `Always` の選択画面と `permissions set to <policy>`。起動時の境界を超える選択は拒否し、再起動用の引数を案内する。 |

- **`Local model` の選択**：loopbackのOllama / LM Studioへモデル在庫を問い合わせる。ツール対応を確認できたモデルを選び、成功時に `local model set to Ollama · <model>` 等を表示する（候補がなければ `no connected local models`）。なお、推論強度を選ぶ画面ではない。
- **workflowの変更**：workflowの実行方式と段階をTUIの中で変えるコマンドはない。起動時の `--workflow-mode`・`--phase`、または設定の `[workflow]` で決める（[利用ガイド](usage.md#workflowと厳密履歴)を参照）。

### 状態・ヘルプ・表示

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `/status` | 現在の設定、利用条件、使用量、workflow、管理状態を確認する。モデルへの送信や接続確認は行わない。 | アカウント・利用条件・usage/workflow・可用性・管理診断を項目ごとに表示。対話ID、project root（canonicalize済み）、保存済みログイン状態・使用登録、provider/model/effort、承認・sandbox、tokens、phase/skills、未確認事項、audit、CAT等。 |
| `/diff` | 未コミットの変更を見る。 | `diff:` に続く未stage・stage済みの差分。未追跡ファイルは `?? <path>` で名前だけを表示。最大200行、変更なしなら `(no changes)`。 |
| `/help`、`/` | 利用できるコマンドと主なキーを調べる。 | `commands:` に続く15個のコマンド名と説明、続けて `keys:` とキーの一覧。 |

※ `/status` の `tokens` は観測済みの使用量であり、アカウントの残り利用枠ではない。認証・モデル・MCPの接続や、capacityの空きを確認済みという意味でもない。

### キー操作とマウス操作

`/help` の `keys:` には、次の操作が出る。

| キー | 動作 |
| --- | --- |
| `Esc` | 実行中は約2秒以内に2回押すと実行を止め、実行中の子（subagent）にも停止を要求する。1回目は `Press Esc again to interrupt` と表示するだけである。すでに起動したOSサブプロセスは強制終了しない。 |
| `Esc` `Esc` | 入力欄が空の待機中に続けて2回押すと、巻き戻す位置を選べる。 |
| `Ctrl+C` | 実行中は実行を止める。待機中は2回押すと終了する。 |
| `Ctrl+O` | 最後の本文があるassistant返答をclipboardへコピーする（確認画面が出る）。実行中に押すと、実行の終了後に押し直すよう案内する。 |
| `PageUp`・`PageDown` | 会話をスクロールする。実行中も使える。 |

- **ドラッグ選択によるコピー**：ログイン画面・ダイアログ・実行中も、可視文字をドラッグして離すと選択範囲を直接clipboardへコピーする（非表示の秘密値は対象外。追加の確認画面は出ない）。
- **URLリンクの起動**：リンクは `Ctrl-click`、端末が通知する場合は `Cmd-click` で開く（通常のクリック・ドラッグでは開かない。Terminal.appのCmd＋単クリックは未対応のため `Ctrl-click` を使う）。
- **ローカルパスのFinder表示（macOS）**：会話に表示された実在するファイル名やローカルパスを宛先とするMarkdownリンクを `Ctrl-click`（端末対応時は `Cmd-click`）すると、Finderでそのファイルの所在を表示する（ファイル自体は開かない）。相対パスはproject rootから解決し、`src/main.rs:12:3` のような行・列指定、日本語・折り返されたパス、インラインコードで示された空白入りのファイル名も対象になる。Webリンクや存在しないファイルはFinderで開かない。

### 会話の作成・再開・保存

| コマンド | 役割 | 主な出力・操作 |
| --- | --- | --- |
| `/new` | 元会話を残し、空の会話を始める。 | 会話画面をresetして待機状態へ戻る。新しいIDは `/status` の `Session ID` で確認できる。 |
| `/new fork` | 現在の履歴を別の会話IDへ複製して分岐する。`/model` で選んだproviderは引き継ぐ。 | `v2セッションへ分岐しました: <ID>`。 |
| `/resume` | 保存会話を選んで開く。会話に記録したprovider・モデルが選べるときは、それを最初から選ぶ。 | `resume a conversation` と、経過時間・message数・previewの一覧。`↑` `↓` で移動、`Enter` で選択、`Esc` で取消。候補1件なら選択位置は変わらない。 |
| `/export [path]` | 確認後、会話原文のeventをMarkdownへ新規保存する。 | `T17 完了: <path>`。省略時は `polaris-export-<時刻>.md`。既存ファイルは上書きせず、上限16MiB。 |
| `/init` | 確認後、project rootに `AGENTS.md` の雛形を新規作成する。 | `T10 完了: <path>`。既存ファイルは上書きしない。 |
| `/quit`、`/exit`、`/q` | TUIを終了する。 | 保存会話があれば `Resume this session with: polaris --resume <ID>`。未処理入力や下書きがあれば終了を拒否する場合がある。 |

- `/resume` で会話を開いても、現在の作業ファイルと保存状態が一致しない場合は**閲覧のみ**になる。
- `/new`・`/new fork`・`/resume` は別の操作であり、IDは `/status` の `Session ID` で確認できる。
- 履歴の圧縮は自動で行い、手動で起動するコマンドとオプションはない。turn-onlyが有効な既定の設定では圧縮しない。閾値の決め方は[コンテキスト効率化](context-efficiency.md#圧縮と履歴保存)を参照。

#### 会話ごとのプロバイダ・モデルの記録と引き継ぎ

別の会話を開く操作（`--resume` での起動、`/resume`）は、その会話に記録したproviderとモデルを、このプロセスが提供できるとき最初から選ぶ。記録が無い会話は、保存した設定（`/memory configure` などで保存したもの）のproviderとモデルを選ぶ。

一方、`/new fork` と巻き戻しは「今開いている会話の子を作る操作」なので、保存したproviderを選び直さず、**今使っているproviderを引き継ぐ**（子は親の保存設定を複製するが、`/model` はその設定を書き換えないため、選び直すと人が選んでいないのに親の保存したproviderへ戻ってしまうのを防ぐため）。子は親の記録も複製し、今使っているものと違えば、最初に送る前に書き直す。

- **会話に記録する内容**：provider、モデル、推論強度、`openai` の接続先（`openai` 以外のproviderには付かない。既定の `default` か、`POLARIS_BASE_URL` で指したURLからユーザー情報・クエリ・フラグメントを除いたもの）。TUIが確認なしで書くタイミングは、`/model` で選び終えたときと、入力を送る前に記録が無いか今の選択と違うときである。入力が自動で新しい会話（sidechat）へ回るときは、その会話を作る時点で今の選択を入れ、最初の要求の前から記録がある。`/memory configure` などの設定の保存とは別の項目である。`--remember`・`--tool-memory` などの起動オプションは入らない。推論強度は開くときには選び直さない。
- **保存したローカルモデル（`ollama`・`lmstudio`）の復元**：`/model` の `Local model` と同じ経路で選ぶ。loopbackのサーバーから在庫を取得し、保存したモデルがあってツール対応を確認できたものをローカルの実行枠へ束縛する。現在のモデルは置き換わり、推論強度の表示は空になる。
- **保存したホスト型モデル（`codex`・`openai`）の復元**：起動したproviderが同じときに選ぶ（`openai` は接続先も記録と同じときに限る）。`/model` でローカルモデルへ移っていても、`/resume` でホスト型の会話を開けば起動したproviderへ戻る。
- **記録が無い会話の扱い**：保存した設定があればそのproviderとモデルを選ぶ（接続先の記録は無く、providerとモデルだけで比べる）。記録も設定も無い会話（記録機能導入前に始めて設定も保存していない会話、まだ一度も送らず `/model` も使っていない会話、保存先を持たないlegacy会話）は、現在の選択のまま動く。会話を開いた後に `/model` で別のproviderへ移った場合、その選択は設定を保存しても変わらず、会話に記録される。

#### プロバイダを提供できない場合の送信停止

保存したproviderを提供できないときは、会話を開いて履歴を表示するが、**何も送らない**。送ろうとした入力は入力欄へ戻り、ステータス行に理由を1行で示す。待ち行列から出した入力や、実行中に入力して保存した文章も待ち行列の先頭へ戻り、待ち行列は止まる（次の入力を送ると再開し、先頭から送られる。コマンドは使える）。提供できない会話から `/new fork` や巻き戻しで作った会話も、同じく何も送れない。記録を保存できないとき（別の操作がprojectを使用中、未解決の管理操作がある等）も、`Cannot save the model this chat is held with: ...` を示して何も送らない。

| 提供できない理由 | ステータス行に示す1行（例） |
| --- | --- |
| ローカルのサーバーに接続できない | `This chat needs ollama (qwen3:8b), but its server is not reachable. Start it, then choose the model with /model (Local model).` |
| サーバーに保存したモデルが無い | `This chat needs ollama (qwen3:8b), but its server does not list that model. Add it, then choose it with /model (Local model).` |
| ツール対応を確認できない等、束縛できない | `This chat needs ollama (qwen3:8b), but it cannot be used here (...). Choose another model with /model.` |
| 起動したproviderが違う、または `llamacpp` の別モデル | `This chat needs codex (gpt-6-astra). Restart with POLARIS_PROVIDER=codex, or choose a model with /model.`<br>（※ `llamacpp` は `POLARIS_PROVIDER=llamacpp and --model <モデル>`） |
| `openai` の接続先が違う | `This chat needs openai (local-model) on http://127.0.0.1:8080/v1. Restart with POLARIS_PROVIDER=openai and POLARIS_BASE_URL=http://127.0.0.1:8080/v1, or choose a model with /model.`<br>（※既定の接続先で行った会話は `on the default OpenAI endpoint` と `POLARIS_BASE_URL unset`） |

※ `/model` でモデルを選び直せば、その会話は選んだモデルで送れる。これにより、ローカルモデルで行った会話が、人が `/model` で選ばない限りホスト型へ送られることはない。

#### 旧版のrole束縛が解決できない場合と下書き保存

- **旧版role束縛の解決失敗**：会話に保存したroleの束縛（旧版が保存したもの）が解決できなくなったとき（roleが `agents/` に無い、束縛先のtierにproviderが無い、tierのモデルを確認できない等）は、TUIを終了しない。そのターンは委任を止めて実行し、どのroleへのspawnも拒否する。履歴に `Delegation is off in this chat: role <名前> ...` の1行を会話ごとに1回だけ示す。解決できる束縛は、これまでどおりroleごとのtierへ振り分ける。
- **未送信の下書き保存（v2会話）**：保存済みのv2会話では、入力欄の未送信の下書きを入力が約0.35秒止まるたびに会話へ保存する（空白だけなら消去）。起動時と、`/resume`・`/new`・`/new fork` で会話を切り替えたときに、開いた会話の下書きを入力欄へ戻す。`/` で始まる行は下書きとして保存せず直前の下書きを保ち、`/mcp secret` の行は保存しない。端末を閉じるなど終了処理を通らない場合も、直前の保存までは残る。ほかのプロセスがprojectを使用中、または未解決の管理操作がある間は保存を待ち、約0.35秒おきに再試行する。保存先に障害があると `Cannot save the draft: ...` を表示して終了する（legacy会話には下書き保存はない）。

### ファイルのD&Dと入力リンク

- macOSの端末へファイルをD&Dすると、入力欄に `[ファイル名]` のリンクブロックを挿入する（複数ファイルはそれぞれ別のブロックになる）。ファイル本文は自動では読み込まず、`Enter` までモデルへ送信しない。
- 左右キーはブロックをまたいで移動し、直後で `Backspace` を押すとブロック全体を削除する。下書きの復元や入力履歴の呼び出し後も同じように編集できる（通常の文章は文字単位で編集する）。
- 端末がD&Dをパス文字列として渡す場合は、入力が途切れた後に実在する絶対パスをリンク化する（手動入力したパスも対象）。存在しないファイルやフォルダ、Web URLはファイルブロックへ変換しない。入力・下書きの既存上限を超える貼り付けは、途中まで挿入せず拒否する。

### 認証・アカウント

| コマンド | 役割 | 主な出力・反映時期 |
| --- | --- | --- |
| `/status` | 保存されたログイン状態、現在の使用登録、対話ID、使用トークンを確認する。 | 登録ID・表示名・状態、使用登録の世代、対話ID、入力・出力・cache・総tokens。認証更新や接続確認は行わない。 |
| `/login`、`/login new [表示名]` | ブラウザ認可でアカウントを登録する。 | 認可の案内と登録完了・登録ID。登録だけでは現在の使用登録を変更しない。 |
| `/login list` | 登録済みのアカウントと、使用中の登録を一覧する。確認なしで読み取る。 | 登録数、`<登録ID> / <表示名> / <状態>`、使用中の登録とその世代。 |
| `/login reauth <ID>` | 指定登録を再認証する。 | ブラウザ認可と再認証完了・登録ID。 |
| `/login use <ID>` | 次の送信から使う登録を切り替える。 | `使用アカウントを切り替えました: <ID>`。 |
| `/login label <ID> <表示名>` | 登録の表示名を変更する。 | 変更完了・登録ID。 |
| `/login decider` | 判定器の選択画面を開く。Jevを選ぶと、APIキーを専用画面で受け取って保存する。 | 保存すると `Jev decider saved; it takes effect from the next launch`。実行中の判定器は変わらず、次の起動から有効になる。`decision.local_only` が設定されているとJevは選べない。 |
| `/logout` | 使用中の登録の認証を解除するか、旧単一認証を削除する。 | 追加確認なしで実行し、解除・削除の結果。 |
| `/logout <ID>` | 指定登録の認証を解除する。 | 追加確認なしで実行し、解除完了・登録ID。 |

- TUIの `/account` は廃止し、上記の入口へ集約した（CLIの `polaris account` は保持している）。
- CLIの `polaris login` は単一認証、TUIの `/login` はアカウント登録であり、処理が同一ではない。
- `/status` のログイン状態は保存情報であり、サーバーへの認証成功を再検証した結果ではない。
- `list` や `decider` という表示名でアカウントを登録するときは、`/login new list` のように `new` を付ける。

### MCP

| コマンド | 役割 | 主な出力・動作 |
| --- | --- | --- |
| `/mcp`、`/mcp list`、`/mcp status` | 登録とホストの上限、既知catalog、秘密の参照名を見る。接続は行わない。 | registry revision、serverごとの有効状態・tool数・capability・timeout。 |
| `/mcp enable <server>`、`/mcp disable <server>` | 確認後、projectでの有効状態を保存する。 | `<server> をこのプロジェクトで有効/無効にしました（revision <n>）。次の実行から反映します。`。 |
| `/mcp check <server>` | サーバーに接続してcatalogを取得・保存する。 | `<server>: ツール<n>件。索引を保存しました。`。stdio起動や認証情報の使用を伴うが、モデル送信や個別tool実行は行わない。 |
| `/mcp setup`、`/mcp register [名前]` | 検出候補を選び、確認後に登録する。 | 候補一覧と `<名前> を登録しました。次の実行から反映します。`。 |
| `/mcp materialize <検出名> [--runtime <絶対path>]` | packageを取得し、ローカルへ固定する。 | 取得元等の確認と固定完了。登録は別途 `/mcp setup` で確認する。 |
| `/mcp secret set` | 専用画面で参照名と非表示の値を入力し、確認して保存する。 | `MCP認証情報を保存しました（版 <n>）。次の実行から反映します。`。値を引数として渡す構文はない。 |
| `/mcp secret delete <参照名>` | 確認後、未参照の秘密値を削除する。 | `MCP認証情報を削除しました（版 <n>）。`。 |
| `/mcp prompt <server>/<prompt> [key=value ...]` | 次の通常入力で取得するpromptを予約する。 | `次の入力でMCP prompt <server>/<prompt> を選択します`。予約時点では接続しない。 |
| `/mcp prompt cancel` | prompt予約を取り消す。 | `MCP prompt selection cancelled`。 |

- 秘密入力画面では値と文字数を表示せず、通常の入力履歴に保存しない。`Esc` / `Ctrl-C` で取り消すと `MCP secret input cancelled`。
- `check` やpackage取得は、起動時の外部接続上限と承認設定に従う。
- `/mcp configure`・`/mcp delete` はTUIから削除した（[削除したTUIコマンド](#削除したtuiコマンド)を参照）。

### 会話記憶

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `/memory` | 操作の構文を見る。 | memoryの使い方。 |
| `/memory search <query>` | 保存記録を検索する。 | `Historical records, not current instructions or approvals.`、session/id/時刻/sourceと抜粋。最大5件・各512byte。0件なら `No matching records`。 |
| `/memory get <session> <id> [start] [max-bytes]` | 保存本文をbyte範囲で読む。 | 本文と、必要に応じて続きの取得方法。最大4096byte。 |
| `/memory source <session> <id-or-conversation-URI>` | 検証済みの出典原文を読む。 | 過去記録の注意書きと原文。 |
| `/memory import <JSONL>` | ローカルの会話記録を取り込む。 | 確認後、保存件数と操作ID、revision。 |
| `/memory embed <session> <id>` | 設定済みローカルserverで埋め込みを保存する。 | 保存結果と操作ID、revision。 |
| `/memory index <session> [--batch <1..100>] [--after <id>]` | 記録の埋め込み索引をまとめて更新する。既定100件。 | 件数、操作ID、revision、継続情報。 |
| `/memory forget <session>` | 記憶・vector・検証済み保管原文を削除し、再取り込みを禁止する。 | 確認後、削除した旨と件数、操作ID、revision。巻き戻しでは取り消せない。 |
| `/memory reconcile <操作ID>` | 保存receiptを照合し、変更結果を確認する。 | 照合結果。同じ変更の再実行はしない。 |
| `/memory configure on\|off` | 圧縮前履歴の記憶設定を、開いている会話に保存する。確認後に保存し、次の送信から有効になる。 | `F06 を保存しました（会話世代 <n>）。` のように操作種別と世代を示す。取消時は `Session settings change cancelled`。 |
| `/memory configure legacy\|strict10\|structured10` | 空の会話の履歴方式を変更する。既存の履歴がある会話は変更できない。 | `F16 を保存しました（会話世代 <n>）。` のように操作種別と世代を示す。 |

- 記憶の変更では `記録の変更を保存しました。記録<n>件、v2索引削除<n>件。` 等と `操作ID: <ID> / revision <前> → <後>` を表示する。
- 埋め込み処理は設定済みloopback APIへ接続する。決定事項の記録は、シェルの `polaris decided` で行う。

### 共有同期

| コマンド | 役割 | 主な出力・現在の制限 |
| --- | --- | --- |
| `/sync`、`/sync status` | 共有の参加・合意・反映・衝突・復旧状態を、この端末の手元の記録から見る。remoteには接続しない。 | 先頭の `Local record (read from this device only; the remote was not contacted)` に続けて、参加中/未参加、revision、解消待ち、未完了操作、復旧用控え等。表示は全て手元の記録で、remoteの現在の状態ではない。 |
| `/sync pull` | 既存の参加情報を使いremoteから受信・統合する。 | `受け取りました: <n>件、解消待ち<m>件。sourceへは未反映です。`。 |
| `/sync leave` | この端末の参加を解除する。 | `This device left the share`。 |
| `/sync apply` | 確認後、同期内容をsourceへ書き込む。 | `<n>件を反映しました。復旧用の控え: <path>`。 |
| `/sync recover <64桁hex-key>` | source適用の保存証拠を照合する。 | 管理操作の照合結果。sourceの再適用はしない。 |
| `/sync push` | 共有内容を送信する。macOS Keychainが前提。 | `C10送信完了: operation=<ID> commit=<hash>`、または共有内容が一致する旨。 |
| `/sync recover <32桁C10-ID>` | 送信結果を照合・復旧する。remote照会を伴う場合がある。 | C10結果。結果未確定なら再送せず照合する案内。 |
| `/sync abandon <32桁C10-ID>` | 確認後、C10操作を照合して中止する。 | 中止通知と `does not prove that nothing was sent`。 |

※ 共有への参加（join）はTUIでは扱わない。シェルの `polaris sync join` を使う。

### 削除したTUIコマンド

次の名前と形は、TUIから削除した。入力しても何も実行せず、保存済みの会話・設定・ファイルも変更せず、代わりの操作を1行（78桁以内）で答える（引数を付けても大文字で入力しても同じ）。`/` の候補と `/help` には載せない。

| 削除した名前 | 代わりの操作 | 入力したときに表示する1行 |
| --- | --- | --- |
| `/apply` | 変更はそのまま依頼し、`/diff` で確かめる。承認方針は `/permissions` で選ぶ。隔離したコピーでの実行はTUIにない。 | `/apply was removed. Ask polaris to make the change, then check it with /diff.` |
| `/clear` | `/new` で空の会話を始める。元の会話は `/resume` に残る。 | `/clear was removed. /new starts fresh and keeps this chat in /resume.` |
| `/compact` | 圧縮は自動で行う。ローカルモデルでは `config.toml` の `context_window` を指定する。 | `Compaction is automatic. Local models: set context_window in config.toml.` |
| `/compare` | シェルで `polaris compare <folderA> <folderB> [folder...]` を実行する。 | `/compare was removed. Run polaris compare <folder> <folder> in a shell.` |
| `/copy` | `Ctrl+O` で最後の返答をコピーする。画面上の範囲はドラッグで選んでコピーする。 | `/copy was removed. Press Ctrl+O to copy the last reply.` |
| `/decided` | シェルで `polaris decided`（一覧）や `polaris decided "<1文>"`（追記）を使う。 | `/decided was removed. In a shell: polaris decided [sentence].` |
| `/decider` | `/login decider` を使う。 | `/decider was removed. Use /login decider.` |
| `/doctor` | シェルで `polaris doctor` を使う。 | `/doctor was removed. In a shell: polaris doctor.` |
| `/env` | シェルで `polaris env set\|plan\|status\|recover` を使う（[環境構築](#環境構築)）。`/` を付けない `env …` の入力も直接操作ではなくなり、通常の文章としてモデルへ送る。 | `/env was removed. In a shell: polaris env set\|plan\|status\|recover.` |
| `/fork` | `/new fork` を使う。 | `/fork was removed. Use /new fork.` |
| `/goal` | 目標はメッセージ本文に書く。 | `/goal was removed. State the goal in your message.` |
| `/history` | 画面で会話をスクロールする。書き出す場合は `/export` を使う。 | `/history was removed. Scroll the conversation, or save it with /export.` |
| `/input` | 実行中は `Esc` を約2秒以内に2回押して停止を要求する。1回目は `Press Esc again to interrupt` と表示するだけで、入力欄は変わらない。 | `/input was removed. Press Esc twice to stop the running turn.` |
| `/instruction` | 実行中に入力した文章は待ち行列へ入り、実行終了後の次のturnで処理される。 | `/instruction was removed. Text typed during a run is queued for the next turn.` |
| `/phase` | 起動時の `--phase <段階>`（新しい会話だけ）か、設定の `[workflow] initial_phase` で指定する。 | `/phase was removed. Start polaris with --phase <name> (new chats only).` |
| `/pwd` | `/status` の `Project root` 行で、project rootを見る。 | `/pwd was removed. /status shows the project root.` |
| `/review` | レビューを通常の文章で依頼する。 | `/review was removed. Ask polaris in plain words to review your changes.` |
| `/roles` | TUIにはrole定義を表示しない。role定義は `agents/<型名>/SKILL.md` にあり、探す場所は[subagent](subagents.md)に書いてある。 | `/roles was removed. Role definitions live in agents/<name>/SKILL.md.` |
| `/run` | `Esc` を2回押して実行を止める。turn上限は起動時の `--max-turns <n>` で指定する。 | `/run was removed. Press Esc twice to stop a run; set --max-turns at launch.` |
| `/sandbox` | `/status` の `sandbox`・`Writable roots`・`Approval` の各行で、sandboxと承認方針を見る。sandboxの変更は、新しい起動の `--sandbox` で行う。エージェントを介さずsandbox内で実行する操作は、CLIの `polaris sandbox -- <実行物>` に残っている。 | `/sandbox was removed. /status shows the sandbox and the approval policy.` |
| `/session` | `/status` で対話ID・モデル・providerを見る。モデルは `/model` で選ぶ。履歴方式は `/memory configure <方式>` か起動時の `--history-mode` で指定する。保存したprovider・モデルの表示と `/session configure` はなくなった。 | `/session was removed. /status shows the session; /model sets the model.` |
| `/setting` | シェルで `polaris setting git` を使う（Linuxだけで使えた `/setting git` の代わり）。 | `/setting was removed. In a shell: polaris setting git.` |
| `/skills` | `/status` の `skills` 行で、いまの段階が使うskillを見る。 | `/skills was removed. /status lists the skills in use for this phase.` |
| `/subagents` | `Esc` を2回押して実行を止める。実行中の子にも停止を要求する。 | `/subagents was removed. Press Esc twice to stop the run and its subagents.` |
| `/tool-memory` | 起動時の `--tool-memory off\|history\|retrieval` で選び、埋め込みは `--tool-memory-embedding-url` と `--tool-memory-embedding-model` を組で指定する。`/memory configure` などで設定を保存した会話では、保存した設定が優先する。 | `/tool-memory was removed. Start polaris with --tool-memory <mode>.` |
| `/workflow` | 保存済みの会話は `polaris --resume <ID> --workflow-mode manual\|adaptive\|off` で変える。新しい会話の既定は設定の `[workflow] enabled`・`mode`。 | `/workflow was removed. Use polaris --resume <ID> --workflow-mode <mode>.` |
| `/mcp configure` | `/mcp setup` を使う。Unityの固定配置は、シェルの `polaris mcp configure` で行う。 | `/mcp configure was removed. Use /mcp setup, or polaris mcp configure.` |
| `/mcp delete` | `/mcp disable <server>` でそのprojectでの利用を止める。認証情報は `/mcp secret delete <参照名>` で削除する。 | `/mcp delete was removed. Use /mcp disable <server> or /mcp secret delete.` |
| `/sync join` | シェルで `polaris sync join` を使う。 | `/sync join was removed. In a shell: polaris sync join.` |

※ 末尾の3つ（`/mcp configure`・`/mcp delete`・`/sync join`）は、一覧に残るコマンドの一部の形だけを削除したものである。それぞれのコマンドの他の形は、これまでどおり使える。

---

## シェルで使うCLI

### 環境構築

Rustの既存Command Line Toolsを使う場合は、起動時に `POLARIS_ENVKIT_APPLE_TOOLCHAIN=command-line-tools` を指定する（未指定時は現在のApple developer選択を維持する。詳細は[利用ガイド](usage.md#固定profileによる環境構築)を参照）。

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `polaris env set <profile> [--path <directory>] [--version <constraint>]` | 固定profileの環境を構築する。モデル認証は不要。 | 計画、`Execute this exact plan? [y/N]`、検証結果とreceipt/private runtimeの場所。 |
| `polaris env plan <profile> ...` | 取得前の固定計画を確認・保存する。 | 対応版、資源、変更先、SHA-256と保存先。対象の構築はしない。 |
| `polaris env set <profile> ... --plan-directory <retained-root> --approve-plan <SHA-256>` | まだ開始していない保存計画を、同じ対象・版・SHA-256への明示承認で実行する。 | 通常setと同じ。入力変更や開始済み計画は拒否する。 |
| `polaris env status` | 定義と版を列挙する。 | 各profileの `available` と、組合せごとの検証状態についての案内。 |
| `polaris env status --operation <retained-root> [--path <project>]` | 保存計画と生成物・runtimeを照合する。 | stage、一致/競合/未完了、receipt hashのJSON。通信・process・publishを繰り返さない。 |
| `polaris env recover --operation <retained-root> [--path <project>]` | 検証済みreceiptの最終管理記録だけが欠けた場合に照合して補う。 | 照合結果。途中のpublishや内容不一致は未完了のまま保持する。 |

- `--path` は `set` / `plan` では導入対象、`status` / `recover` では操作を所有するprojectの場所を指す。全profileはmacOS arm64向けである。
- `available` は固定資源が定義済みであることを示し、取得・導入・動作が今回検証済みという意味ではない。検証結果はprofile・adapter・実行binary・OS・対象・必要なnative toolchainを束縛したlocal receiptで確認する。

### 起動・診断・補完・判断器（decision）管理

#### 基本の起動・診断・補完

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `polaris` | 対話TUIを起動する。 | 会話、入力欄、ツールの実行状況。認証がなければ条件に応じて認証方法の選択画面。 |
| `polaris -p "<指示>"` | 指示を1回実行して終了する。 | stdoutへ回答本文。stderrへworkflow・ツール診断、`tokens: in ... / out ... / cache ... / total ...` 等。モデル接続・ツール実行・監査保存を伴う。 |
| `polaris exec [<指示>\|-]` | `-p` と同じ非対話実行。省略または `-` ならstdin全文を読む。 | 上と同じ。 |
| `polaris sandbox -- <実行物> [引数...]` | エージェントを介さず、指定プログラムをsandbox内で実行する。 | 子のstdout/stderrと終了コード。失敗時はsandboxエラー。 |
| `polaris doctor` | インストールとローカル設定を診断する。 | `Decision capacity (read-only):` で物理メモリの観測、容量帯の候補順、実行可否が未検証であることを表示（統合メモリは専用VRAMと区別する）。続いて `Credentials:`、`Provider resolution:`、`Sandbox:`、`State:`、巻き戻し候補、AGENTS到達量等。接続成功の確認ではない。 |
| `polaris common-tests <plan.json\|->` | JSONで指定したブラックボックス試験をsandbox内で実行する。 | JSONの `result: passed / failed / unavailable`、試験対象、各case、fallbackの要否等。指定プログラムの実行と一時領域の使用を伴う。 |
| `polaris completion <shell>` | シェル補完scriptを生成する。 | script本文をstdoutへ出す。対応は `bash` / `zsh` / `fish` / `elvish` / `powershell`。導入は別操作。 |
| `polaris --help`、`polaris help [command]` | CLIの構文を調べる。 | コマンド・引数・説明。`polaris mcp configure --help` のように絞れる。 |
| `polaris --version`、`polaris -V` | バージョンを見る。 | `polaris 0.3.0-rc`。TUIに `/version` はない。 |

※ 一般的な成功は終了コード `0`、操作失敗は `1`、構文誤りは `2`。`sandbox` は子の終了コードを返す。`doctor` の終了コード `0` は、モデル等への実接続成功を示さない。

#### 型付き判断器（decision）の管理

判断器の管理コマンドは2026-10-21の実装を反映している。**現在の受入済みprofileは0件のため、Clefの取得・導入はまだ利用できない。**

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `polaris decision list` | package登録済み判断profileと容量の推薦を表示する。 | JSONの `registered_profiles`・`capacity`・注意書き。現在の登録は0件。導入・接続・推論・backend変更なし。 |
| `polaris decision verify <profile>` | 導入済み固定generationを読み取り専用で検証する。 | worker/modelの全size・SHA、受入subjectのrevision・量子化・generationをJSON表示。未受入・未導入・破損・非対応は失敗。copy・有効化・推論なし。読み取り後の状態や実行可否の保証ではない。 |
| `polaris decision plan <profile> --worker <絶対path> --model <絶対path>` | 固定artifactの導入内容を確認する。 | 新しいtransactionの計画JSONと `consent_sha256`。取得元、license/NOTICE、component、size/SHA、導入先。copyなし。未受入・配布情報不足なら理由を表示して終了。 |
| `polaris decision import <profile> --worker <絶対path> --model <絶対path> [--yes]` | 今回の計画を確認後、固定artifactを新generationへcopyする。 | 計画JSON、`y/n`、導入または取消/失敗の通知。非対話は明示 `--yes` が必要。network・backend有効化・推論なし。既存generationを上書きしない。 |
| `polaris decision plan <profile> --worker <絶対path> --model <絶対path> --repair` | 既存generationを保持する修復計画を確認する。 | 通常の計画に加え、旧generationの識別情報と `.recovery-*` の保持先を表示。copyなし。 |
| `polaris decision repair <profile> --worker <絶対path> --model <絶対path> [--yes]` | 検証したartifactで修復する。 | 計画JSON、確認、修復結果と旧generationの保持先。旧treeは追加ファイルを含めて保持し、選択・有効化は変更しない。 |
| `polaris decision plan-download <profile> [--repair]` | 固定配布元からの取得・導入計画を確認する。 | 取得URLと転送許可先、size/SHA、用途、license/NOTICE、導入先、取得容量と必要ディスク空き。通信・copyなし。固定download情報がない場合は失敗。 |
| `polaris decision download <profile> [--repair] [--yes]` | 今回の計画を確認後、artifactを取得・検証して導入する。 | 計画JSON、`y/n`、導入または取消/失敗の通知。HTTPSの固定配布先だけに接続し、一時保存した両ファイルのsize/SHAを照合する。既存generationがあれば `--repair` なしでは拒否し、修復時は旧treeを保持する。選択・有効化・推論なし。 |

- `download` の確認はその場で作る計画に対して行い、`plan-download` の表示を後から承認する方式ではない。
- 必要ディスク空きは取得用と導入用の一時領域・予備を含む。取得・検証・導入全体の期限は2時間で、期限後は取消を伝えて処理の終了を待つ。終了状態を確定できない場合は `decision verify` で再確認する。通常起動や初回判断で自動取得は行わない。

### よく使う起動オプション

| オプション | 役割 |
| --- | --- |
| `--model <ID>` | モデルを指定。省略時は `POLARIS_MODEL`、未設定ならTUIは `gpt-6.1-sol`、単発実行は `gpt-6-astra`。 |
| `--account <登録ID>` | 送信に使う登録アカウントを指定。 |
| `--effort low\|medium\|high\|xhigh\|max` | rootの推論強度を固定。省略時、TUIは自動、非対話実行は `xhigh`。`ultra` は受け付けない。 |
| `--max-turns <n>` | 1runのturn上限。既定20。 |
| `--sandbox read-only\|workspace-write\|full-access` | 実行隔離を指定。既定 `workspace-write`。 |
| `--approval never\|on-request\|always` | 承認方針を指定。既定 `on-request`。 |
| `--audit <path>` | 監査ログの保存先。 |
| `--remember` | 圧縮前履歴を保存し、project別の検索索引を作る。 |
| `--tool-memory off\|history\|retrieval` | 大きなツール結果の保存・参照方式。既定 `off`。 |
| `--tool-memory-embedding-url <URL>`、`--tool-memory-embedding-model <ID>` | ツール記憶の埋め込み接続先とモデル。必ず組で指定。 |
| `--history-mode legacy\|strict10\|structured10` | 会話履歴の方式。`strict10` には固定したローカル埋め込み設定が必要。 |
| `--resume <ID>`、`--fork <ID>` | 保存会話を再開、または別UUIDへ分岐する。同時指定不可。 |
| `--workflow-mode manual\|adaptive\|off` | workflowの実行方式を指定。 |
| `--prompt-profile default\|unattended` | ルートのsystemに加える内部プロファイルを指定。本人の `[prompt] profile` より優先する。 |
| `--phase <段階>` | `general` / `brainstorm` / `specify` / `implement` / `review` / `verify` / `deliver` を指定。`resume` / `fork` との同時指定不可。 |
| `--mcp-external` | MCPの実行・登録を許す起動時の上限。操作ごとの確認は別途行う。 |
| `--mcp-prompt <SERVER/PROMPT>`、`--mcp-prompt-arg KEY=VALUE` | 初回要求の前に使うMCP promptを1件選ぶ。引数は複数指定可能。 |
| `--web-search disabled\|cached\|live` | 現状は `disabled` のみ利用可能。`cached` / `live` は開始前に拒否。 |

- トップレベルに `--provider` 引数はなく、providerは環境変数等で設定する（`POLARIS_PROVIDER=codex` はChatGPT認証、`openai` はAPIキーを使う）。
- `polaris status`・`polaris session` は存在せず、TUI内で `/status` を使う。

### 認証・アカウント

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `polaris login` | ブラウザを使い、単一のChatGPT認証を保存する。 | `Logged in: <保存path>`。失敗時 `Can't log in: <理由>`。 |
| `polaris logout` | 単一認証の保存資格情報を解除する。 | `Logged out: <path>`、または `Not logged in`。Codexの保存領域は変更しない。 |
| `polaris account list` | 複数アカウントの登録状態を表示する。 | `<登録ID>  利用可  <表示名>  利用枠: 未取得` 等。未登録なら単一認証を使用中という案内。 |
| `polaris account login [--label <名前>]` | ブラウザ認証を行い、アカウントを新規登録する。 | 認可の案内 → `登録しました: <登録ID>`。対話端末が必要。 |
| `polaris account reauth <登録ID>` | 登録済みアカウントを再認証する。 | `再認証しました: <登録ID>`。 |
| `polaris account logout <登録ID>` | 指定登録を解除する。実行中runは次の送信時に止まる。 | `解除しました: <登録ID>`。 |
| `polaris account label <登録ID> <表示名>` | 表示名を保存する。 | `表示名を設定しました: <登録ID>`。 |

※ 利用枠の観測は別processから引き継がれず、一覧の「未取得」は残量0を意味しない。保護された保存領域を開けない場合は、`アカウントを開けません: <理由>` 等を表示する。

### MCPの管理

`--project <dir>` で対象projectを指定できる（省略時は現在のディレクトリ）。登録はアカウント共通で、有効・無効はproject単位。`list` も保存領域を準備する経路を通るため、ファイルを一切作らないとは限らない。

| コマンド | 役割 | 主な出力・副作用 |
| --- | --- | --- |
| `polaris mcp list` | 登録・有効状態・既知catalog・秘密の参照名を見る。 | 登録の版、`<server-ID> 有効/無効 ツール<n>件/カタログ未確認 <接続先>`、認証情報の参照名。秘密値は表示しない。 |
| `polaris mcp enable <server>`、`disable <server>` | 現projectの利用設定を変更する。 | `<server> をこのプロジェクトで有効/無効にしました。次の実行から反映します。`。 |
| `polaris mcp secret-set <参照名>` | stdinパイプの1行を秘密値として保存する。 | `<参照名> を保存しました。次の実行から使えます。`。端末への直接入力は拒否する。値をコマンド引数へ書かない。 |
| `polaris mcp secret-delete <参照名>` | 保存した秘密値を削除する。 | `<参照名> を削除しました。`。参照中などは拒否される。 |
| `polaris mcp check <server>` | サーバーへ接続し、ツールcatalogの取得と停止を確認する。 | `<server>: ツール<n>件`。通信、stdioサーバーの起動、保存認証の使用、索引更新を伴う。モデルは使わない。 |
| `polaris mcp setup [--yes]` | Codex/Claude設定から検出した候補を確認し、登録する。 | 候補cardと確認 → `<名前>: 登録しました。次の実行から使えます。`、または非対応・未登録の理由。 |
| `polaris mcp materialize <名前> [--runtime <path>] [--yes]` | launcher形式のpackageを取得して固定する。 | 取得元・配置先・通信の確認 → `<package> <version> を固定しました` と実行方法。downloadと保存を行う。登録は別途 `setup`。 |
| `polaris mcp configure <server> --preset unity-local-v2 --source <絶対dir> [--yes]` | 既存Unity登録1件のruntimeを専用領域へコピーし、登録を更新する。 | コピー元・hash・除外・配置先・設定差分の確認 → `<server> を構成しました（登録の版 <n>）。次の実行から反映します。`。起動・download・接続確認は行わない。 |

※ `configure` の詳細は[利用ガイド](usage.md#登録済みunity-mcpの固定配置)を参照。`check` の成功はcatalog取得の確認であり、Unity Editorなどの操作成功を示さない。

### 会話記憶の管理

`--project <dir>` 対応。埋め込みURLとモデルは組で指定し、接続先はloopbackに限定する。検索・参照結果は過去の記録として扱う。

| コマンド | 役割 | 主な出力 |
| --- | --- | --- |
| `polaris memory import <file.jsonl>` | 現projectに一致するJSONLを取り込む。 | `<n>件を取り込みました`。 |
| `polaris memory search <query> [--session <ID>] [--limit <1..20>]` | 保存した会話を検索する。埋め込み設定時はqueryをローカルserverへ送りhybrid検索。 | JSONの `kind: historical_evidence`、過去記録というnotice、`results`。hitはsession/id/role/source/excerpt/score等。 |
| `polaris memory get <session> <id> [--start <byte>] [--max-bytes <byte>]` | 保存本文を取得する。 | JSONの `record`。範囲指定時は `range.start/end/total_bytes`。範囲取得は既定512、上限4096byte、UTF-8境界を検証する。 |
| `polaris memory source --session <UUID> <source-ID> [--start <byte> --end <byte>]` | v2要約の出典IDを照合し、原文を取得する。 | 検証済みの原文テキスト。`start` / `end` は組で指定する。 |
| `polaris memory embed <session> <id> --embedding-url <URL> --embedding-model <ID>` | 指定本文をローカルserverで埋め込み、vectorを保存する。 | `Embedding saved`。 |
| `polaris memory index <session> [--batch <1..100>] [--after <ID>] --embedding-url <URL> --embedding-model <ID>` | 会話をまとめて埋め込む。既定100件。 | `<n>件の埋め込みを保存しました。続きの開始ID: <ID>`。 |
| `polaris memory forget <session>` | 本文・vector・保管原文を削除し、その会話の再取り込みを禁止する。 | 削除件数、v2索引件数、再取り込みを禁止する旨。巻き戻しでは取り消せない。 |

※ `search` には任意で `--embedding-url <URL> --embedding-model <ID>` を追加できる。操作失敗時は `記憶操作に失敗しました: <理由>` をstderrへ出す。

### 複数端末の同期

同期は、remoteとの受信・送信、同期用領域の状態、projectへの反映を別々に扱う。`C08` は共有資格情報の束縛、`C10` は共有内容の送信を記録する操作IDである。CLIの `join`（C08）と `push`（C10）は現状macOS Data Protection Keychainが前提。

| コマンド | 役割 | 主な出力・確認 |
| --- | --- | --- |
| `polaris sync status` | 参加と同期の状態を見る。 | `共有:`、`最後に合意した内容:`、`手元の記録:`、`解消待ち:`。保存領域を準備する場合がある。 |
| `polaris sync join --remote <HTTPS> --share-id <ID> --invitation-id <ID> --expires <UNIX秒> --account <Keychain名> [--exclude <名前>...] [--yes]` | 招待された共有に参加し、資格情報を束縛する。 | C08操作IDと確認card → `Credentials bound and share joined.`。 |
| `polaris sync join --rebind-credential --account <Keychain名> [--credential-choice <識別prefix>] [--yes]` | 共有資格情報を再束縛する。 | C08確認 → `Credential rebinding confirmed.`。 |
| `polaris sync join --recover <操作ID> [--yes]` | C08の未完了操作を照合する。 | `Credential rebinding reconciled and completed.` 等。 |
| `polaris sync join --abandon <操作ID> [再照合用引数] [--yes]` | C08操作を明示的に中止する。 | `Credential rebinding abandoned.`。必要な引数は `--help` で確認する。 |
| `polaris sync push [--yes]` | 対象を記録し、remoteへ送信する。 | C10確認card → `C10送信完了: operation=<ID> commit=<hash>`、または共有内容が一致している旨。 |
| `polaris sync recover <操作ID>` | C10の結果を、再送せず照合する。 | 完了・結果未確定などのC10結果。 |
| `polaris sync abandon <操作ID> [--yes]` | C10を再確認して中止する。 | `C10操作を照合して中止しました: ...（未送信の証明ではありません）`。 |
| `polaris sync push --recover <ID>`、`--abandon <ID> [--yes]` | 上記recover/abandonの別入口。 | 上と同じ。 |
| `polaris sync pull` | remoteから受信し、機械的に解ける変更を同期用領域で統合する。 | `受け取りました: <n>件の変更。projectへの反映は別の操作で行います。`。衝突時は双方を保持しpathと理由を表示。 |
| `polaris sync apply` | 合意済み内容をprojectへ書き込む。 | `<n>件を反映しました。復旧用の控えは<path>にあります。`、または反映済みの通知。未解消の衝突は拒否。 |
| `polaris sync leave` | この端末の参加を終了する。 | 参加終了、または未参加の通知。共有履歴と相手側は残る。 |

※ C08 / C10の確定は端末での確認、または `--yes` を必要とする。結果未確定は未送信を意味せず、同じ送信を繰り返す根拠にはならない。

### 定型作業・比較・確認文・決定事項

| コマンド | 役割 | 主な出力・現在の制限 |
| --- | --- | --- |
| `polaris setting git [--project <dir>]` | Git配置を検出し、不足する `.gitignore` 規則を追加する。 | Gitの検出結果と、追加した規則または追加不要の通知。対象は `.next/`・`node_modules/`・`coverage/`。Git init/commitは行わない。 |
| `polaris compare <folderA> <folderB> [folder...]` | 名前とサイズからフォルダの類似性を調べる。 | フォルダの組、類似度、共通件数、提案と理由。本文の読取、移動、削除は行わない。 |
| `polaris handoff --summary "<概要>" --check "<確認>"... [--project <dir>] [--run <世代>] [--attempt <ID>]` | 変更ファイルを基に、実機確認を頼む文面を生成する。 | 対象、変更一覧、概要、確認手順、結果の依頼。変更がなければ生成しない。人へは送信しない。 |
| `polaris spare [--allow] [--reserve <0..100>] [--candidates <n>]` | 余剰枠を使った依頼外の整理を開始できるか判定する。 | 未許可、または利用枠の観測がないため停止する通知。**現状のCLIでは整理を開始しない。** |
| `polaris decided "<1文>"`、`polaris decided add "<1文>"` | projectの決定事項を追記する。 | 時刻と文章、`<project>/.polaris/decisions.csv` のpath。 |
| `polaris decided`、`polaris decided list` | 決定事項を古い順で見る。 | 時刻・文章の一覧、件数、CSV path。0件なら追記の案内。 |

---

## モデルが呼ぶツールと画面の読み方

- **ツール実行の表示**：`⏺ read(...)` などは呼び出したツール、`→ ...` は結果の要約、`done` / `failed` はそのツール処理の結果である（表示が省略される場合もある）。`done` だけでは、利用者の依頼全体が完成したとは判定できない。
- **画面下部の構成**：上から「実行状態の行」「入力欄」「モデルと作業ディレクトリの行」の順に並ぶ。入力欄は上下の灰色の罫線で区切り、背景色は付けない。モデルの行の右端にはworkflowの段階（`workflow: implement` の形。workflowが無効なら非表示）が出る。その下には、現在または直近のrunで起動したsubagentの数（`subagents 2/4 done · 1 running · 1 failed` の形。subagentがなければ非表示）が出る。`done`・`running`・`failed` はそのrunで起動した子を状態別に数えたものである。

### 基本ツール

| 基本ツール | 役割 | 返す結果の形 |
| --- | --- | --- |
| `read` | ファイルの指定行、またはフォルダ直下の項目を読む。`mode=outline` ではファイルの構造だけを読む（既定は `full`）。 | 行番号付き本文、または `file` / `dir` 等と名前の一覧。`outline` は「Structure only (not file contents)…」で始まり、定義・見出し・キーの行と行番号、行数と大きさを返す。存在しないpathや拒否対象は理由を返す。保存結果・会話原文URIの参照にも使う。 |
| `write` | ファイル全体を書き込む。既存は上書きし、必要な親フォルダを作る。 | `wrote <n> bytes to <path>`、または失敗理由。 |
| `edit` | 指定した旧文字列が1か所だけ一致するとき置換する。 | `replaced 1 occurrence in <path>` に続けて、`After the edit:` と変更した行の前後（最大60行・3KB）。一致0件・複数件は失敗。抜粋は `POLARIS_ECONOMY_DISABLE=edit-excerpt` で止まる。 |
| `bash` | sandbox内でshell commandを実行する。 | stdout/stderr、または終了コード・policy・出力を含むエラー。通常32KiBで省略。 |
| `skill` | skillを検索し、名前が完全一致した場合は本文を読む。 | 検索候補の名前・説明、またはskill本文。`q=""` は一覧。 |
| `spawn` | 独立した作業を子agentへ委譲する。 | `type`・`ok`・`result` または `error` を持つJSON配列。 |

※ `find`・`grep`・`ls` は独立したツール名ではなく、必要に応じて `bash` から使うshell commandである。`read` も現在はフォルダ一覧に対応している。

### 条件付きツール

使えるツールはworkflowの段階、権限、hostの接続状態によって変わる（すべてが常時使えるわけではない）。内部helper用の `--confined-*` や、host発行のauthority引数は通常の利用者操作には含めない。

| 条件付きツール | 役割 | 返す結果・現在の制限 |
| --- | --- | --- |
| `mcp_catalog` | MCP候補の検索・選択、resourceや保存chunkの読取。 | 候補、部分取得の有無、選択状態、出典付き本文、次offset等のJSON。 |
| `mcp_<hash>` | 選択済みの外部MCPツールを呼ぶ。 | 出典付きのtext/structured/resource等。大きい結果はhandleと抜粋。名前はcatalog identityから生成する。 |
| `mcp_setup` | MCP候補の検出と、承認した候補の登録。 | 候補JSONまたは登録結果。外部接続上限と承認に従う。root専用。 |
| `setting` | 内部の環境構築計画と、許可されたGit除外規則の整理。 | 計画やwritten/reason等のJSON。package導入は行わない。 |
| `computer` | macOS appのaccessibility候補を読み、操作可否を示す。 | app名・候補件数・目標・候補text。**現状は操作selector未接続で、実操作は行わない。** |
| `state` | workflow状態・差分を読み、revision付きで遷移する。 | phase/revision/承認・検証状態等のJSON。 |
| `workflow_artifact` | routine変更契約の提案や、不変artifactの読取。 | artifact参照や本文、workflow revision等のJSON。採否・ID・hash・公開はhostが管理する。 |
| `verification` | hostが固定した検証checkpointを準備・実行する。 | checkpoint IDとprepared/recorded/rejected等。モデルにはprepare/runのみを公開し、publishはhost専用。 |
| `clarify` | 利用者への質問を記録し、そのturnを終える。 | 最大3問と、質問だけを返すよう促す結果。回答は次の通常入力として受ける。 |

---

## 現在の提供状況で注意する点

- **バージョン確認**：シェルで `polaris --version` を実行する。TUIの `/version`・`/usage`・`/effort` は存在しない。
- **廃止・統合されたTUIコマンド**：`/web-search`・`/models`・`/browse`・`/attachment`・`/recipe`・`/handoff`・`/remember`・`/account` は削除した。モデル選択は `/model`、macOSでのファイル所在の表示は会話中のファイル名への `Ctrl-click`（端末対応時は `Cmd-click`）を使う。エージェント内部のWeb検索経路と提供条件は維持している。
- **環境構築コマンドの移行**：`polaris setting nextjs` は廃止した。環境構築は `polaris env set <profile>` へ移した（旧コマンドの別名ではなく、固定計画の確認と専用runtimeによる導入を行う）。
- **ツール名とコマンド名の違い**：`read` や `skill` はモデルが呼ぶツール名であり、`/read`・`/skill` というTUIコマンドではない。
- **モデルと推論強度の変更**：`/model` で変更するのはモデルのみ。推論強度の固定指定は起動時の `--effort` で行う。
- **巻き戻し操作**：空の入力欄で待機中に `Esc` を2回押す。正常完了して保存された対象を選び、変更予定を確認し、`r` で確定する（中断したturnは候補に含まれない）。
- **未提供のオプション・機能**：`--web-search cached/live` は現在利用できない。`spare` も、名前から想定される一連の作業はまだ実行しない。
- **本一覧の検証範囲**：この一覧の確認では、認証・MCP・モデルへの実接続や、状態を変更するコマンドの再実行は行っていない。

---

## 実装の参照先

- **TUIの名前・alias・構文**：[slash.rs](../crates/polaris-tui/src/slash.rs)
- **TUIの画面とdispatch**：[lib.rs](../crates/polaris-tui/src/lib.rs)、[render.rs](../crates/polaris-tui/src/render.rs)
- **`/memory configure`**：[session_commands.rs](../crates/polaris-tui/src/session_commands.rs)
- **TUIのローカル変更**：[local_actions.rs](../crates/polaris-tui/src/local_actions.rs)
- **TUIの認証・MCP・記憶**：[account.rs](../crates/polaris-tui/src/account.rs)、[mcp_commands.rs](../crates/polaris-tui/src/mcp_commands.rs)、[memory_commands.rs](../crates/polaris-tui/src/memory_commands.rs)
- **CLIの引数・入口**：[main.rs](../crates/polaris-cli/src/main.rs)
- **CLIの管理処理**：[mcp.rs](../crates/polaris-cli/src/mcp.rs)、[memory.rs](../crates/polaris-cli/src/memory.rs)、[sync.rs](../crates/polaris-cli/src/sync.rs)、[account.rs](../crates/polaris-cli/src/account.rs)
- **ツールの定義・公開条件と実行**：[polaris-tools/lib.rs](../crates/polaris-tools/src/lib.rs)、[agent.rs](../crates/polaris-core/src/agent.rs)
- **構成・保存先・導入方法**：[利用ガイド](usage.md)