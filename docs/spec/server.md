# 任意接続サーバー・Web 管理画面・MCP・同期

Lectra の任意接続バックエンド（FastAPI API、バックグラウンドワーカー、Streamable HTTP MCP サーバー、Google Drive 同期調停、Web 管理画面）の仕様。デスクトップアプリは本サーバーに依存せず単体完結する。**サーバーおよび同期機能は現在未完成であり、デスクトップ UI からは未露出。**

対象コード：`server/src/lectra_server/**`、`server/web/src/**`、`server/{docker-compose.yml, .env.example, pyproject.toml, nginx.conf}`、`shared/python/src/lectra_core/policy.py`

## 1. アーキテクチャ・配備・データベース

- **構成（`docker-compose.yml`, `main.py`）**: 全ポートを `127.0.0.1` にバインドするローカル／VPN 向け構成。
  - `db`: PostgreSQL 16 + `pgvector`（内部 `backend` ネットワーク）。
  - `api`: FastAPI（`127.0.0.1:8765`）。`max_json_size` 既定 32 MiB（音声 `PUT` 除く）、`max_chunk_size` 既定 64 MiB。エラー応答は `{"error": {"code", "message", "retryable", "request_id"}}` で統一（`retryable: true` は 429/503 のみ）。`/healthz` 等を除き `Cache-Control: private, no-store` を付与。
  - `web`: nginx（`127.0.0.1:8766`）。SPA 配信および `^/(v1/|healthz$)` の API プロキシ。
  - `worker`（プロファイル `worker`）: 外向き HTTP で API に接続する推論ワーカー（DB 非接続）。
  - `mcp`（プロファイル `mcp`）: `create_mcp_app()` のみ公開する専用インスタンス（`127.0.0.1:8767`、`LECTRA_MCP_ENABLED=true`、`LECTRA_ADMIN_BOOTSTRAP_TOKEN=""`）。
- **設定と Default Deny（`config.py`）**: `LECTRA_` プレフィックスの環境変数で設定。既定は `sync_enabled=True`, `search_enabled=True`、一方で `remote_asr_enabled`, `remote_summarize_enabled`, `mcp_enabled`, `drive_sync_enabled` はすべて `False`。
- **データベース（`db.py`, `models.py`）**: ローカル既定は SQLite（WAL、`BEGIN IMMEDIATE`）、本番想定は PostgreSQL。起動時に `migrate()` が `schema_migrations` を検証・適用する（Postgres では `vector` / `pg_bigm` 拡張が利用可能なら有効化し、`segments.search_text` に GIN 索引を作成）。日時は UTC エポックミリ秒で保存し ISO-8601 `Z` で返す。
- **音声保存（`api/audio.py`）**: `{audio_storage_dir}/{session_id}/{chunk_id}` に一時ファイル + `fsync` + `os.replace` で原子的に保存する。

## 2. 認証・端末ペアリング・ポリシー・監査ログ

- **トークンと権限（`auth.py`, `admin.py`）**:
  - すべてのトークンは SHA-256 ハッシュのみ DB に保存する。
  - 種別：`device`（`lct_`）、`worker`（`lct_worker_`, `jobs:worker`）、`mcp`（`lct_mcp_`, `archive:read`）、`admin`（`lct_admin_`, `archive:manage`）。
  - `LECTRA_ADMIN_BOOTSTRAP_TOKEN` はループバック接続のみ許可する。
  - 書き込み系リクエスト（`write=True`）は `User` 行を `SELECT ... FOR UPDATE` でロック後にトークンを再検証し、失効と競合しないこと・`sync_cursor` の順序がコミット順と一致することを保証する。
  - ホスト CLI `lectra-admin` で `create-owner`、`issue-token`、`revoke-token`、`pairing-code` を操作できる。
- **端末ペアリング（`api/devices.py`）**:
  - `POST /v1/devices/pairing-codes` でワンタイムコード（既定有効期限 300 秒）を発行し、`POST /v1/devices/pair`（未認証）で原子的に消費して `lct_*` トークンを払い出す。
  - `DELETE /v1/devices/{device_id}` で端末を失効させる（冪等）。
- **ポリシー（`lectra_core/policy.py`, `services/archive.py`）**: グローバル無効化と各拒否フラグが常に勝つ。`remote_audio` / `remote_transcript` / `remote_summary` は `server_sync_allowed` との両立を要求。違反時は `403 policy_denied`。
- **監査ログ（`services/audit.py`, `api/admin.py`）**: 端末失効・ペアリングコード発行・管理トークン発行・MCP 公開切替、および Origin・認証検証を通過した既知 MCP ツールの呼び出しを記録する（Origin / 認証拒否や未知ツール名は記録されない）。本文・クエリ・トークンは一切記録せず、拒否時は `target_id = None`・`result_count = 0` とする。

## 3. 同期・検索・ジョブ API

- **セッションと増分同期（`api/sessions.py`, `api/audio.py`）**:
  - `PUT /v1/sessions/{session_id}`：正規ハッシュ `ETag` / `If-Match` による楽観ロック（欠落時 409、不一致時 412、削除済み 409）。同一内容の再送は冪等。
  - `DELETE /v1/sessions/{session_id}`：論理削除（トゥームストーン）を記録する（ディスク上の音声ファイル自体は削除しない）。
  - `PUT .../transcripts/{revision_id}` / `summaries/{summary_id}` / `audio/{chunk_id}`：正規ハッシュによる不変性検証（不一致時は `409 immutable_conflict`）。要約は `validate_citations` で根拠発言の時刻一致を検証する。音声はストリーミング受信時にバイト数と SHA-256 を検証し、取得時は `Range` リクエストに対応。
  - `GET /v1/sync/changes`：オーナー単位の単調増加 `cursor` で増分取得。削除済みセッションの非トゥームストーン変更やポリシー不許可データは除外する。
- **検索と質問（`api/search.py`, `services/search.py`）**:
  - `POST /v1/search`：`fulltext` / `semantic` / `hybrid`（既定）の 3 モード。論理削除されておらず `server_sync_allowed` かつ `remote_transcript_allowed` のセッションの `current_revision_id` のみ対象。埋め込みは `EmbeddingRow`（JSON 保存）または `LocalHashEmbeddingAdapter` で Python 側スコア計算する。
  - `POST /v1/ask`：ローカル検索抜粋の箇条書き応答のみ対応（外部プロバイダーは `403 provider_disabled`）。
- **ジョブキューとワーカー（`api/jobs.py`, `worker/runner.py`）**:
  - `POST /v1/jobs`（`Idempotency-Key` 必須）：`asr` / `summarize` / `embed` を受け付ける。`export_sync` は未実装のため、モデル指定の有無にかかわらず `422 model_unavailable` で拒否し、ジョブを作成しない（セッション未存在・所有者不一致は先に別のエラー）。各機能フラグとセッションポリシーを検証。
  - ワーカー API（`/v1/workers/claim`, `heartbeat`, `complete`, `fail`）：リース期限切れジョブを自動回収し、一時障害のみ指数バックオフ（30 秒起点、上限 1,800 秒）で再試行する。
  - `lectra-worker`：`asr`（`faster-whisper`、任意 `[asr]` extra）、`summarize`（`LocalExtractiveLLMAdapter`）、`embed`（`LocalHashEmbeddingAdapter`）を実行する。

## 4. MCP サーバー（`mcp/server.py`）

- 単一 Streamable HTTP JSON-RPC 2.0 エンドポイント `POST /mcp`（対応バージョン `2025-06-18`, `2025-03-26`）。
- ゲート：`mcp_enabled=True`、`Origin` 許可リスト（`cors_origins`）、`lct_mcp_` トークン（`archive:read`）。対象セッションは未削除かつ `server_sync_allowed=True` かつ `mcp_allowed=True` のみ。
- 読み取り専用ツール 8 種（すべて `readOnlyHint=True`）：`search`、`fetch`、`list_courses`、`list_sessions`、`get_transcript`、`get_summary`、`get_assignments`、`get_recording_metadata`。
- 1 レスポンス上限 20,000 文字で、項目単位のページング（`next_cursor`）を行う。`next_cursor` は切り詰められた本文の続きを返すものではなく、各ツールの切り詰め上限は次の通り：`get_transcript` は発言 9,000 文字（`truncated` 付き、セグメント参照の `fetch` は 12,000 文字まで）、`get_summary` は本文 9,000 文字・引用 40 件まで、`get_assignments` は本文 4,000 文字まで（`truncated` なし）。Origin・認証検証を通過した既知ツールの呼び出しを監査ログに記録する。

## 5. Google Drive 同期調停（`services/drive_sync.py`, `api/drive.py`）

- サーバーは Google OAuth 資格情報を持たず、Google API も直接呼ばない。`drive_bindings` テーブルで単一書き込みオーナー（`desktop` / `server`）と外部ファイル版数の排他制御（`reserve` / `confirm` / `handoff`）のみ調停する。
- `drive_sync_enabled=True` およびセッションの `SERVER_SYNC` + `CLOUD_STORAGE` を要求する。

## 6. Web 管理画面（`server/web/src/**`）

- React 19 + TypeScript + Vite + `@serendie/ui`（`colorTheme="tsutsuji"`, Squircle 統一）+ `@serendie/symbols` + `i18next`（日英対応）。
- Bearer トークンを `sessionStorage` に保持。未認証・未接続時はデモデータ（`live: false`）で読み取り専用表示する。
- 6 画面：`dashboard`（KPI・ワーカー・機能フラグ）、`library`（横断検索・同期済み一覧）、`detail`（メタデータとポリシーバッジのみ）、`jobs`（ジョブ進捗）、`privacy`（セッション単位の MCP 公開切替と監査ログ）、`settings`（ペアリングコード発行と端末失効）。
