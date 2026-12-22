# AI 要約・チャット・ライブラリ・検索・エクスポート

Lectra デスクトップの要約生成、AI チャット、講義ライブラリ・詳細画面・文字起こし編集、横断検索、エクスポート、および Python 推論ワーカー連携の仕様。

対象コード：`desktop/src-tauri/src/{chat.rs, chat_tools.rs, local_summary.rs, exporter.rs, worker_bridge.rs}`、`desktop/worker/src/lectra_worker/main.py`、`shared/python/src/lectra_core/{ai_adapters.py, exporter.py, llm_agent.py, llm_providers.py, llm_rate.py, llm_usage.py, text_processing.py, time_utils.py, schema.py}`、`desktop/src/pages/{SessionDetailPage.tsx, LibraryPage.tsx, ChatPage.tsx, ExportPage.tsx}`、`desktop/src/components/{CommandPalette.tsx, GenerationProgressCard.tsx, HighlightText.tsx, StreamedMarkdown.tsx, SummaryMarkdown.tsx}`

## 1. 要約アーキテクチャ

### 実行エンジンとルーティング
- **内蔵 AI（`llamacpp`）**: Python ワーカー経由でローカルの `llama-server`（OpenAI 互換 `/v1/chat/completions`）を呼び出す。接続先はループバック（`127.0.0.1` / `localhost` / `::1` の HTTP）のみ許可。起動ごとの Bearer API キー、`temperature: 0.2`、`enable_thinking: false`、入力上限 `12,000` 文字、タイムアウト 900 秒。
- **クラウド API（`cloud`）**: `openai`、`anthropic`、`gemini`、`openrouter`、`cerebras`、`custom`（ユーザー情報を含まない HTTP/HTTPS URL）の 6 プロバイダーに対応。入力上限 `200,000` 文字（Cerebras は `90,000` 文字）、タイムアウト 300 秒。
  - 全体設定で `summary_engine == "cloud"` を選択した場合、UI にセッション個別のクラウド AI 切替を設けていないため、要約・AI チャット・ライブ Q&A ではセッション個別の `policy.cloud_ai_allowed` を上書きして全講義の送信を許可する（意図的な仕様）。
  - API キーはヘッダー送信のみで URL には含めず、エラー文字列からも自動マスクする（最大 500 文字）。
  - 推論パラメータ：OpenAI `o1`/`o3`/`o4`/`gpt-5`/`gpt-6` は `reasoning_effort: "low"`（400 時にフォールバック）、Cerebras は `reasoning_format: "parsed"`、Gemini 3/4 は `thinkingConfig` を段階的に試行。
- **抽出型ローカル要約（`local-extractive`）**:
  - Rust 実装（`local_summary.rs`, `lectra-extractive-v1`）：外部依存なしの決定的抽出。2,400 文字ごとに最大 3 文（4 文字以上）を時系列で抽出（上限 40 件）。`課題・試験情報` はキーワード抽出（0 件時は規定文）、`重要語句` は定義表現を優先、`復習問題` は AI エンジン必須の注記付き抜粋を返す。
  - Python ワーカー実装（`LocalExtractiveLLMAdapter`）：各 2,400 文字チャンクの先頭 3 セグメントを抽出（`custom_prompt` は非対応）。

### テンプレート・分割統合・根拠（Citation）
- テンプレート：`講義要約`（旧名 `lecture_summary`）、`重要語句`、`課題・試験情報`、`復習問題`、`custom`（自由プロンプト必須）。
- `課題・試験情報`（非カスタム）は事前に関連発言とその前後 1 セグメントを抽出し、該当なし（または分割要約がすべて「なし」）なら根拠 0 件の規定メッセージで即終了する。
- 文字数上限を超える文字起こしは発言境界で分割して部分要約（`stage: "part"`）し、最後に統合（`stage: "merge"`）する。
- **根拠の検証**: 発言を `[S<n>]`（自己発言は `（自分）` 付与）で渡し、出力の `[S<n>]` や範囲指定（最大幅 50）を実在する `(revision_id, segment_id, start_ms, end_ms)` に解決して行末に最大 3 個の `[MM:SS]` チップを付与する。無効な参照は除去し、ワーカー側でも再検証する。

### レート制限・使用量・ストリーミング
- **レート制限（`llm_rate.py`, `worker_bridge.rs`）**: 61 秒窓で `per_minute` を制御。送信時刻をワーカーから `request_sent` イベントで Rust に通知し、ワーカー再起動を跨いで直近 120 秒分を保持する。待機中は `stage: "rate_wait"` を通知。HTTP 429 は `per_minute` 設定済みの場合のみ 1 窓待機して 1 回再試行する（未設定の 429 とタイムアウトは自動再試行しない）。HTTP 5xx（500/502/503/504）は未受信時のみ最大 1 回再試行する。
- **トークン使用量（`llm_usage.py`）**: 分割要約やツール呼び出しを跨いで `input_tokens` / `output_tokens` を合算する（未報告時は `None`、推測しない）。OpenAI 互換では `stream_options.include_usage` を試し、4xx 拒否時は記憶して以後送らない。
- **ストリーミング表示**: 0.06 秒間隔で進捗を間引き送信。`reasoning_content` / Anthropic `thinking_delta` / Gemini `thought` / `<think>` タグを思考欄に分離。`StreamedMarkdown` は文字単位で滑らかに描画し、生成途中の `[C<n>]`/`[S<n>]` マーカー除去や未閉じ `**` の補完を行う。

## 2. AI チャット（`chat.rs`, `chat_tools.rs`, `ChatPage.tsx`）

- **対象範囲**: 全講義横断（`course_id = None`）または 1 科目内（`course_id = Some(...)`）、新しい講義順。質問長は 1〜2,000 文字。
- **ルーティングとポリシー**:
  - **内蔵 AI（`local`）**: 常にローカル検索（FTS5 RAG）で関連箇所を抽出して `llamacpp` に渡す（ツール呼び出しは使わない）。
  - **クラウド API（`cloud`）**:
    - `summary_engine == "cloud"` のときは対象範囲の全講義と会話履歴を許可する（全体設定でクラウドを選択した際の意図的な仕様）。それ以外では `PolicyAction::CloudAi` で許可された講義のみに絞り、未許可のローカル応答が混入しないよう会話履歴を空にする（全講義が未許可なら `cloud_not_allowed` で中断）。
    - まず読み取り専用ツール呼び出しを試し、モデル非対応（`TOOLS_UNSUPPORTED`）なら RAG 抽出方式にフォールバックする。
  - **フォールバックの明示**: LLM 失敗時でも関連箇所がヒットしていれば上位 6 件を抜粋表示し、`fallback: true`・`provider: "local-search"` を返す。
- **クラウド用読み取り専用ツール（`chat_tools.rs`, `llm_agent.py`）**:
  - `list_lectures(title_contains?, offset?)`: 50 件ページングで講義一覧（`L1..Ln`、日時、科目、題名、長さ、文字起こし・要約有無）を返す。
  - `search_lectures(query, lecture_id?)`: FTS5 検索（最大 12 件、前後 1 セグメント付き、各 600 文字、`[C<n>]` 付与）。
  - `read_transcript(lecture_id, start_seconds?, cursor?)`: 約 400 文字ブロック（`[C<n>]`）を 1 回最大 12,000 文字まで順次読み込み。
  - `read_summary(lecture_id)`: テンプレートごとの最新要約を最大 8,000 文字で返す。
  - 実行上限：最大 8 ラウンド（レート制限時は `min(8, max(2, per_minute // 2))`）、1 ラウンド最大 6 呼び出し、総読み込み予算は `max_chars * 0.8`。プロバイダー固有の思考署名等はそのまま折り返す。
- **ローカル RAG 検索（`chat.rs`）**: 文字種別（漢字・カタカナ・英数）分割＋ 3 文字以上漢字の 2-gram 展開＋課題/要点/直近トリガー語展開で検索し、最大 14 パッセージ（前後 1 セグメント付き、600 文字上限）を抽出。ヒットなしまたは直近質問時は最新 3 講義の要約または冒頭（1,800 文字上限）を補う。
- **履歴保存**: SQLite（`chat_sessions` / `chat_messages`）に思考・根拠・モデル名・所要時間・使用量を含めて保存。送信履歴は直近 8 ターン・最大 6,000 文字。ストリーミング中はキャンセル可能（`CancelGuard`）。

## 3. ライブラリ・講義詳細・文字起こし編集・検索

- **ライブラリ（`LibraryPage.tsx`）**: タイトル検索（ハイライト付き）、並び替え（新しい順 / 古い順 / 長い順 / タイトル順）、絞り込み（すべて / 未分類 / 科目別 / ゴミ箱）、科目の作成・改名・削除、講義の改名・科目変更・ゴミ箱移動・復元・完全削除。録音中セッションは操作不可。
- **講義詳細と音声同期（`SessionDetailPage.tsx`）**:
  - 音声プレイヤー（再生/停止、±10 秒、波形シーク、0.75x〜2x 倍速、`Space`・左右矢印ショートカット）。
  - 再生時刻から二分探索で現在発言をハイライトし、自動追従スクロール（任意）に対応。タイムスタンプチップ・文書スパン・要約の根拠チップをクリックすると該当時刻へシークする。
  - 表示切替：タイムライン表示（時刻・話者・コピー・編集ボタン）と文書表示（連続テキスト）。ページ内絞り込みは編集後・原本の両方を検索する。
- **原本不変の編集（Verbatim First）**:
  - 発言のインライン編集（`Ctrl/Cmd+Enter` 保存、`Esc` キャンセル）は原本を上書きせず、`parent_revision_id` を持つ派生リビジョン（`origin: "manual"`）を作成する。
  - 編集済み発言はバッジ付きで元の `verbatim` を下に薄く表示する。リビジョン切替や「原本に戻す」（`parent_revision_id === null`）が可能。
  - ブックマークやメモ機能は未実装。
- **横断検索（`CommandPalette.tsx`）**: `Ctrl+K` / `⌘K` で起動。140 ms デバウンスで FTS5 全文検索（最大 6 件、クリックで該当時刻から開く）、タイトル/科目一致（最大 4〜5 件）、画面ナビゲーションを統合表示する。

## 4. エクスポート（`exporter.rs`, `lectra_core/exporter.py`, `ExportPage.tsx`）

- **対応形式**: デスクトップ（Rust / UI）は `md`、`txt`、`json`、`srt`、`vtt`、`csv` の 6 形式（Python `lectra_core` には `ass` も存在）。単一セッション単位のエクスポートのみ対応。
- **オプション**: 文字起こし・要約・メタデータ・話者の出力有無、編集版の優先使用、フィラー除去・繰り返し除去（エクスポート時の非破壊整形）、タイムスタンプ形式（`none` / `start` / `start_end` / `word`。Rust 実装では `word` は `start_end` と同等に処理）、ファイル名テンプレート（`{date}`, `{title}`）。
- **形式固有の仕様（Rust 実装）**:
  - `csv`: Excel の日本語文字化け防止に UTF-8 BOM + CRLF を出力し、先頭が `= + - @ \t \r` のセルには `'` を付けて数式インジェクションを防ぐ。
  - `srt` / `vtt`: タイムスタンプ必須（`none` 指定時は警告）。
  - `json`: 保存済みの `TranscriptRevision` 原本をそのまま出力し、フィラー・繰り返し除去が適用されない旨を警告する。
- **プレビューと安全な書き出し**:
  - プレビューは初期折りたたみ。展開時に 200 行単位で遅延取得する。
  - `ExportGuard` により `..` およびアプリデータディレクトリ内（`<data_dir>/exports/` を除く）への書き込みを拒否（シンボリックリンク対策で正規化前後を検査）。一時ファイルへ書き出して `sync_all` 後、`hard_link`（上書き禁止時）または `rename`（確認済み上書き時）で原子的に配置する。

## 5. Python 推論ワーカープロトコル（`worker_bridge.rs`, `lectra_worker/main.py`）

- **プロトコル**: `jsonl-v1`（UTF-8 JSON-lines over stdio、Windows の cp932 化を防ぐため stdin を UTF-8 再設定）。
- **メソッド**: `health`、`summarize`、`answer`、`embed`（128 次元 blake2b trigram ハッシュ、現在 UI/検索からは未使用）、`test_cloud`。
- **イベント（ワーカー → Rust）**: `progress`（0.06 秒間引き）、`request_sent`（レート制限記録）、`tool_call`（Rust が `tool_result` を返すまで同期応答待ち）。
- **クラッシュ・出力分離**:
  - 遅延起動の別プロセス。ワーカー側で fd 1 を IPC 専用に複製し、`sys.stdout` を `stderr` に向けることで標準出力の汚染を防ぐ。`stderr` は専用スレッドで常時読み捨て（末尾 240 文字のみマスク保持）。
  - タイムアウト：既定 120 秒、LLM 要約は 30 分、チャット応答は 10 分。要求中にワーカーが異常終了すると実行中の要求には `WorkerError::Crashed` が返り（自動再試行はしない）、次の呼び出し時に最大 3 回まで自動再起動する。キャンセル時はプロセスを終了・リセットする。
  - 起動解決順：`LECTRA_WORKER_PROGRAM` 環境変数 → 同梱 `vendor/lectra_core` があれば内蔵 Python で実行（未導入時は `LECTRA_RUNTIME_MISSING`） → `uv run --offline --project` で実行。
