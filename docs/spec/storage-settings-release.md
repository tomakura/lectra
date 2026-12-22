# データ保存・設定・ポリシー・UI 基盤・リリース

Lectra デスクトップのローカル永続化、保存先移動、設定・機密管理、Default Deny ポリシー、同期アウトボックス、共通スキーマ、UI シェル・i18n・自動更新、および CI/リリースの仕様。

対象コード：`desktop/src-tauri/src/{lib.rs, commands.rs, storage.rs, storage_location.rs, settings.rs, policy.rs, secrets.rs, maintenance.rs, sync_outbox.rs, models.rs, messages.rs}`、`desktop/src-tauri/{tauri.conf.json, Cargo.toml, capabilities/default.json}`、`desktop/src/{App.tsx, api/client.ts, i18n.ts, pages/SettingsPage.tsx, components/AppUpdateCard.tsx, components/StorageLocationsCard.tsx, hooks/useAppUpdater.ts}`、`shared/schema/{src/index.ts, v1/session.schema.json}`、`.github/workflows/{ci.yml, release.yml}`

## 1. データ保存・ディレクトリ構成・メンテナンス

### SQLite とオンディスク構成（`storage.rs`, `commands.rs`）
- `<recordings_dir>/archive.sqlite3` を `WAL` モード・`foreign_keys = ON` で運用する。
- マイグレーション（`schema_migrations` で管理）：
  - **v1**: `devices`（初回起動時にローカル UUID 端末を自動生成）、`courses`、`sessions`（論理削除 `deleted_at`・`version`・`current_revision_id`）、`audio_chunks`、`transcript_revisions`、`segments`、`segments_fts`（FTS5 `trigram`）、`summaries`、`jobs`（`idempotency_key` 一意）、`sync_outbox`、`connector_bindings`。
  - **v2**: `app_settings`、`sync_outbox` / `connector_bindings` の拡張列。
  - **v3**: `chat_sessions`、`chat_messages`、`jobs.error_history_json`。
- ディレクトリ構成：
  - `<recordings_dir>/`: `archive.sqlite3`、`recordings/<session_id>/{audio/<track_id>/<chunk_id>.<ext>, manifest.json, transcript/<revision_id>.json, summaries/<summary_id>.json}`、`exports/`。
  - `<app_dir>/`（固定）：`storage.json`、`runtimes/`、`models/`（既定）、`cache/playback/<session_id>/`、`cache/asr_checkpoints/<job_id>.json`、`tmp/`。
- **原子的・耐久書き込み（`write_file_durable`）**: 一時ファイル書き込み → `sync_all` → リネーム（Windows の OS エラー 5/32 は 100 ms 間隔で最大 10 回再試行）→ Unix 親ディレクトリ `sync_dir`。音声チャンク・マニフェスト・文字起こしリビジョン JSON ミラーに使用。
- **全文検索（`search_fulltext`）**: 論理削除されていないセッションの `current_revision_id` のみを対象とする。3 文字以上は FTS5 `trigram` + BM25、2 文字以下（日本語の短い語等）または FTS 0 件時は `LIKE %q%` に補完フォールバックする。
- **起動時復旧（`lib.rs`）**: `sync_outbox` の `in_flight` を `pending` に戻し、`jobs` の `queued`/`running` を `failed` にして日英メッセージ付きで `error_history_json`（上限 20 件）へ追記する。
- **パス検証**: `session_id` / `track_id` / 音声拡張子の許可リストと `canonicalize` によるディレクトリトラバーサル防止を徹底する。

### データディレクトリ解決と保存先変更（`lib.rs`, `storage_location.rs`）
- `app_dir` 解決順：`LECTRA_DATA_DIR` 環境変数 → Tauri `app_data_dir()` → OS 既定（macOS `~/Library/Application Support/app.lectra.desktop`、Linux `$XDG_DATA_HOME/app.lectra.desktop`、その他 `~/.lectra`）。
- `<app_dir>/storage.json` にカスタム `recordings_dir` と次回起動時の旧データ削除キュー（`cleanup`）を保存する。`recordings_dir` が指定されていて起動時に開けない場合はフォールバックせずネイティブエラーダイアログを出して終了する。
- 保存先変更（録音データ / モデル）：録音中・文字起こし中・モデル取得中は拒否。絶対パス・非ネスト・既存なら空ディレクトリを要求し、録音データはさらにネットワークドライブ（Windows UNC/`DRIVE_REMOTE`、macOS 非ローカル、Linux NFS/CIFS）を拒否した上で SQLite WAL + リネーム検査を通す。コピーとファイルサイズ照合後にポインタを更新し、アプリを再起動して次回起動時に旧データを掃除する。

### 音声保持期間と削除（`maintenance.rs`）
- **自動クリーンアップ**: `retention_days`（既定 365 日、`0` で無制限、`7..=3650`）。起動時にバックグラウンドスレッドで期限超過セッションの音声ファイル・マニフェスト・再生キャッシュ・`audio_chunks` 行を削除し、文字起こしと要約は保持する（録音中セッションは除外）。あわせて不要な旧全尺 WAV キャッシュも掃除する。
- **ゴミ箱と完全削除**: 論理削除（`Soft`）で `deleted_at` 設定と未送信アウトボックス取消。個別の完全削除（`Hard`）で DB 行・音声ディレクトリ・再生キャッシュを削除し、リモートやエクスポート済みコピーは消えない旨を `DeletionReport` で通知する。「ゴミ箱を空にする」（`empty_trash`）は各セッションを完全削除したうえで個別の `DeletionReport` は破棄し、削除件数のみを返す。

## 2. 設定と機密管理（`settings.rs`, `secrets.rs`, `SettingsPage.tsx`）

- 設定は `app_settings` テーブルの `"app"` キーに JSON 保存し、読み込み時に `AppSettings::default()` とマージして前方互換性を保つ。
- **設定値への秘密情報混入防止**: キー名（`secret`, `token`, `password`, `api_key` 等）と値パターン（`sk-`, `lct-`, `ghp_`, `Bearer `, URL ユーザー情報等）を拒否する。
- **初期値（Default Deny）**: 自動録音（`auto_record_enabled` / `zoom_auto_start` / `timetable_auto_start`）・時間割自動参加（`timetable_auto_join`）・マイク収録（`microphone_enabled`）・クラウド ASR フォールバック（`cloud_asr_fallback_enabled`）・サーバー接続（`server_url`）はすべて初期 OFF / `None`。
- **既定の動作設定**: 言語 `ja`、テーマ `system`（UI では `light`/`dark` 選択）、再接続猶予 30 秒、チャンク長 30 秒、保持期間 365 日、内蔵 AI 要約（`summary_engine: "builtin"`, `llm_model_id: "qwen3.5-9b-gguf"`）、ASR `cohere-transcribe-2.0`、リアルタイム字幕 ON（対応環境は `moonshine-small-ja`、非対応は `cohere-transcribe-2.0-nano`）、録音後・取り込み後の自動文字起こし ON。
- **旧設定マイグレーション**: 起動時に旧 `ollama` 設定を内蔵 AI（`builtin` + 対応 GGUF ID）へ自動移行する。
- **OS キーリング（`secrets.rs`）**: `keyring` v3（macOS Keychain / Windows Credential Manager / Linux Secret Service）にサービス名 `"Lectra"`、アカウント `"cloud-api:{provider}"` で API キーを保存する。UI には設定済み有無（`bool`）のみ返し、実値はクラウド呼び出し直前にのみ読み出す。
- **設定画面（`SettingsPage.tsx`）**: 「一般」「モデル」「保存」「このアプリについて」の 4 タブ構成。

## 3. ポリシーと同期アウトボックス（`policy.rs`, `sync_outbox.rs`）

- **Default Deny（`SessionPolicy`）**: `server_sync_allowed`、`remote_audio_allowed`、`remote_transcript_allowed`、`remote_summary_allowed`、`cloud_ai_allowed`、`cloud_storage_allowed`、`mcp_allowed` の 7 フラグはすべて初期 `false`。Server 宛ての Audio / Transcript / Summary 送信は `server_sync_allowed` と各個別フラグの両方が必要であり、Google Drive 宛てはデータ種別を問わず `cloud_storage_allowed` のみを検査する。ただし、全体設定で `summary_engine == "cloud"` を選択した場合は、要約・AI チャット・ライブ Q&A においてセッション個別の `cloud_ai_allowed` を上書きして全講義を許可する（意図的な仕様）。
- **ログマスキングと許可リスト**: `redact_log_message` でエラー・ジョブ履歴・アウトボックスエラー中のトークンや認証ヘッダーを `[REDACTED_SECRET]` に置換する。外部ヘルプリンク（5 件）や macOS 設定 URL（4 件）は固定許可リストのみ。`lectra-audio` プロトコルは登録済みセッションのみ配信する。
- **同期アウトボックス（`sync_outbox.rs`）**:
  - 対象は `server` と `google_drive`。エンキュー時と送信直前の両方でポリシーを検証し、セッションポリシーで禁止された場合は未送信エントリを即座に `cancelled` にする。
  - 単一同期オーナー（`desktop` / `server`）を `connector_bindings` で管理し、オーナー切替時は `external_file_id` を引き継ぐ。
  - 再送制御：401 → `needs_reauth`、403 → `permission_denied`、409/412 → `conflict`（新規版作成または確認済み上書きで解決）、429/5xx/通信障害 → 指数バックオフ（5 秒起点、最大 3,600 秒、最大 10 回で `failed`）。
  - サーバー接続時（`on_server_connected`）は API メジャー版 `1` とスキーマ `1.*` を検証し、既存セッションの一括エンキューは行わない（`enqueued_on_connect: 0`）。
  - ※サーバー連携および Google Drive 同期は未完成機能であり、現在のデスクトップ UI には `server_url` 設定や同期操作の画面は露出していない（基盤実装のみ存在）。

## 4. 共通データスキーマ（`shared/schema/`）

- スキーマバージョン `1.0`（`v1/session.schema.json` は JSON Schema Draft 2020-12、`additionalProperties: true` で前方互換）。日時は UTC ISO 8601、音声位置は半開区間 `[start_ms, end_ms)` の整数ミリ秒。
- `desktop` と `server/web` が `@lectra/schema` を共有するため、型変更時は `pnpm build:schema` を先に実行する。

## 5. UI シェル・i18n・デモモード・自動更新

- **UI シェル（`App.tsx`）**: 初回設定未完了時はフルスクリーンの `OnboardingPage`、完了後は 7 画面（`home`, `library`, `detail`, `export`, `chat`, `jobs`, `settings`）を状態ルーティングで切り替える。テーマ固定（`SerendieProvider colorTheme="tsutsuji"`）。録音中はホーム以外の画面上部にミニ録音バーを表示する。
- **i18n（`i18n.ts`, `messages.rs`）**: `ja`（既定）と `en` に対応。フロントエンド（`i18next`）と Rust バックエンド（`messages.rs`）の双方が UI ロケールに応じてメッセージを切り替える（`en` 以外は `ja` に解決）。
- **ブラウザデモモード（`client.ts`）**: `window.__TAURI_INTERNALS__` が無い環境ではメモリ内フィクスチャと `localStorage`（チャット履歴）で UI 単体動作する。
- **自動更新（`useAppUpdater.ts`, `AppUpdateCard.tsx`, `tauri.conf.json`）**:
  - `tauri-plugin-updater` により `https://github.com/tomakura/lectra/releases/latest/download/latest.json` を照会（minisign 公開鍵で署名検証）。
  - 更新確認は初期 ON（設定で OFF 可、間隔既定 24 時間、起動 2.5 秒後に初回チェック）。利用者のデータは送信しない。

## 6. CI とリリース（`.github/workflows/{ci.yml, release.yml}`）

- **CI（`ci.yml`）**: PR ごとに macOS / Windows / Ubuntu x64 / Ubuntu ARM64 で `pnpm typecheck`、`pnpm tauri build`（アップデータ成果物なし）、`cargo test` を実行する。
- **リリース（`release.yml`）**: `v*` タグまたは手動実行で macOS Apple Silicon（`aarch64-apple-darwin`）・Windows x64・Ubuntu x64/ARM64 をビルドし、アップデータ署名（`TAURI_SIGNING_PRIVATE_KEY`）と `latest.json` を含めて GitHub Release を公開する。
- **macOS 署名**: 固定の自己署名証明書（`import-macos-certificate.sh`）を使用し、Apple 公証は行っていない（`tauri.conf.json` の `minimumSystemVersion: "14.2"`、`Entitlements.plist`）。
- **バンドル同梱リソース（`tauri.conf.json`）**: `desktop/worker/src/lectra_worker/*.py`、`desktop/worker/pyproject.toml`、`shared/python/src/lectra_core/*.py`（`worker/vendor/lectra_core/` として同梱）。
