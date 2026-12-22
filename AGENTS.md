# AGENTS.md

Lectra のエージェント向け入口ドキュメント。製品概要は [README.md](./README.md)、機能別の現行仕様は `docs/spec/` を正とする。

## 必須原則（違反しないこと）

1. **desktop 単体完結**: `desktop/` は `server/` に依存しない。アカウント・クラウド・サーバーなしで録音〜文字起こし〜要約〜検索〜編集〜エクスポートが動くこと。
2. **原本不変 (Verbatim First)**: 元音声と未編集 ASR 結果は書き換えない。編集・フィラー除去・要約は派生データ（リビジョン）として別保存する。
3. **Default Deny**: 自動録音・サーバー同期・クラウド AI・Google Drive・MCP 公開は初期 OFF。未許可の外部送信や外部フォールバックを追加しない（`desktop/src-tauri/src/policy.rs`, `shared/python/src/lectra_core/policy.py`）。例外はアプリ更新確認（初期 ON、設定で OFF 可、利用者データ送信なし）。
4. **正直な表示**: スタブ・フォールバック結果は `meta.adapter` の `fallback: true` 等で明示し、実モデルの結果と偽らない。

## 仕様書インデックス（`docs/spec/`）

機能を変更する前に該当の仕様書を読み、挙動や設計意図が変わったら同じコミットで更新する。ここに記載されたものだけを現行仕様として扱う。

- [録音・音声・字幕・Zoom・時間割](docs/spec/recording-zoom.md): 音声収録（Process Tap / WASAPI）、Opus チャンク保存、再生タイムライン、取り込み、リアルタイム字幕、Zoom 検知・自動録音・自動参加、時間割連携
- [文字起こし・モデル管理・内蔵 LLM・自動処理・オンボーディング](docs/spec/asr-models.md): CrispASR、Moonshine / 分離 Python、GGUF モデル管理、内蔵 llama.cpp、録音後自動処理・ジョブ、オンボーディング
- [AI 要約・チャット・ライブラリ・検索・エクスポート](docs/spec/ai-library-export.md): 要約・クラウド API・レート制限、AI チャットと読み取りツール、ライブラリ・詳細・編集・検索、エクスポート、Python ワーカー IPC
- [データ保存・設定・ポリシー・UI 基盤・リリース](docs/spec/storage-settings-release.md): SQLite (WAL + FTS5)、保存先変更、保持期間・削除、設定・キーリング、ポリシー・同期アウトボックス、共通スキーマ、UI・i18n・自動更新、CI/リリース
- [任意接続サーバー・Web 管理画面・MCP・同期](docs/spec/server.md): FastAPI、DB・認証・ペアリング・監査ログ、同期・検索・ジョブ API、MCP サーバー、Google Drive 調停、Web 管理画面（未完成機能）

## アーキテクチャ要点

- **構成**: pnpm workspace（`shared/schema`, `desktop`, `server/web`）+ Rust (`desktop/src-tauri`) + Python (`shared/python`, `desktop/worker`, `server`)。
- **UI → Rust**: Tauri コマンド追加時は `commands.rs` → `lib.rs` の `generate_handler!` → `desktop/src/api/client.ts`（必要ならデモ挙動も）をセットで更新する。
- **i18n**: UI 文字列は `desktop/src/i18n.ts` / `server/web/src/i18n.ts` の日英両方、Rust メッセージは `desktop/src-tauri/src/messages.rs` の日英両方に追加する。
- **OS 差分**: macOS 14.2+ (Apple Silicon) / Windows 11 (x64) / Linux 対応。`#[cfg(target_os = ...)]` の分岐時は他 OS でもビルドが通ること。
- **UI / デザインシステム（Serendie Design System）**:
  - `desktop/`・`server/web/` とも `<SerendieProvider colorTheme="tsutsuji" ...>` と `@serendie/ui` コンポーネントを使用する（使う前に Serendie MCP や型定義で独自 Prop 名を確認）。
  - フォントは同梱の M PLUS 3、アイコンは `desktop/` が Lucide（`SymIcon`）、`server/web/` が `@serendie/symbols`。
  - `app.css` の `@layer` 順序と `@import "@serendie/ui/styles.css";` を変えず、色・余白・文字サイズ・角丸等はすべて Serendie トークン経由（hex / px 直書き禁止）。
  - 形状は **Squircle**（`corner-shape: squircle;`）に統一（`50%` 正円・`9999px` ピル・`IconButton shape="circle"` 禁止）。数字列には `.tabular-nums` / `.mono` を適用する。

## コマンド

リポジトリルートで実行（パッケージマネージャは **pnpm**。`package-lock.json` は管理対象外）。

```bash
pnpm install
pnpm build:schema            # @lectra/schema を先にビルド（typecheck/build の前提）
pnpm typecheck               # schema → desktop → server-web の型チェック
pnpm dev:desktop             # ブラウザで UI のみ確認（http://localhost:1420, デモ状態）
cd desktop && pnpm tauri dev # Tauri アプリとして起動
cd desktop/src-tauri && cargo test     # Rust テスト（同梱 libopus のビルドに CMake が必要）
cd desktop/worker && uv sync --extra dev && uv run pytest   # ワーカーテスト
cd shared/python && uv sync --extra dev && uv run pytest    # lectra-core テスト
cd server && uv sync --extra dev && uv run pytest           # サーバーテスト
```

## 変更時のチェックと禁止事項

- TS 変更は `pnpm typecheck`、Rust 変更は `cargo test`、Python 変更は該当パッケージの `uv run pytest`、`shared/schema` 変更時は `v1/session.schema.json` との整合を確認する。
- コミットは Conventional Commits（例：`feat(desktop): ...`）で論理単位に小さく分ける。
- 禁止：`desktop/` から `server/` への依存、原本の上書き・削除、無許可の外部送信・黙ったクラウドフォールバック、秘密情報や録音・モデルファイルのコミット、Serendie トークン外の hex/px 直書きや正円・ピル形状の新規追加。
