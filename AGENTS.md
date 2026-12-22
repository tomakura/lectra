# AGENTS.md

Lectra のエージェント（Claude Code / Codex）向け作業ガイド。製品概要は [README.md](./README.md)、要件は [docs/SPEC-01-desktop.md](./docs/SPEC-01-desktop.md) / [docs/SPEC-02-server.md](./docs/SPEC-02-server.md) を正とする。

## 必須原則（README より・違反しないこと）

1. **desktop 単体完結**: `desktop/` は `server/` に依存しない。アカウント・クラウド・サーバーなしで録音〜文字起こし〜要約〜検索〜編集〜エクスポートが動くこと。
2. **原本不変 (Verbatim First)**: 元音声と未編集 ASR 結果は書き換えない。編集・フィラー除去・要約は派生データ（リビジョン）として別保存。
3. **Default Deny**: 自動録音・サーバー同期・クラウド AI・Google Drive・MCP 公開は初期 OFF。未許可の外部送信や外部フォールバックを追加しない（ポリシー判定は `desktop/src-tauri/src/policy.rs`, `shared/python/src/lectra_core/policy.py`）。
4. **正直な表示**: スタブ/フォールバック結果は `meta.adapter` の `fallback: true` 等で明示し、実モデルの結果と偽らない。

## リポジトリ構成

```text
lectra/                      pnpm workspace（shared/schema, desktop, server/web）
├── docs/                    仕様書 SPEC-01 (desktop) / SPEC-02 (server)
├── shared/
│   ├── schema/              @lectra/schema: TS 型 + JSON Schema v1（desktop/server-web が参照。先にビルド必須）
│   └── python/              lectra-core: Pydantic モデル, エクスポート, ASR/LLM 契約, ポリシー
├── desktop/                 Tauri 2 + React 19 + Vite 6（macOS 14.2+ Apple Silicon / Windows 11 x64）
│   ├── src/                 UI。App.tsx（ルーティング・状態）, pages/*, components/, i18n.ts（日英）
│   │   └── api/client.ts    Tauri コマンド呼び出し層。非 Tauri 時はブラウザ用デモ状態で動作
│   ├── src-tauri/src/       Rust コア
│   │   ├── lib.rs           起動処理・データディレクトリ解決・invoke_handler 登録
│   │   ├── commands.rs      #[tauri::command] 群（AppState）
│   │   ├── storage.rs       SQLite (WAL + FTS5)
│   │   ├── recorder.rs / audio_capture.rs / session_audio.rs / audio_import.rs   録音・音声
│   │   ├── worker_bridge.rs Python ワーカー起動（uv 経由）と JSON-lines IPC
│   │   ├── llm_runtime.rs   内蔵 AI: llama.cpp ランタイムの取得・検証と llama-server の起動/停止
│   │   ├── model_manager.rs モデルカタログ・HF ダウンロード・検証
│   │   ├── permissions.rs / zoom_window.rs   OS 権限・Zoom 検出（OS 別 cfg あり）
│   │   ├── exporter.rs / local_summary.rs / sync_outbox.rs / settings.rs / policy.rs
│   │   └── tests_backend.rs / tests_model_manager.rs   Rust テスト
│   ├── native/              OS 別キャプチャの参考コード（ビルド対象外。実装は src-tauri の macos_bridge.m / audio_capture.rs）
│   └── worker/              lectra_worker: プロセス分離推論ワーカー（stdio JSON-lines）
└── server/                  任意接続サーバー（FastAPI API, MCP, web 管理画面, docker-compose）
```

## desktop のアーキテクチャ要点

- **UI → Rust**: `client.ts` の `desktopApi` が `invoke()` を呼ぶ。コマンドを追加するときは
  `commands.rs` に実装 → `lib.rs` の `generate_handler!` に登録 → `client.ts` に型付きラッパー →
  必要ならブラウザデモ側の挙動も合わせる、の 4 点をセットで変更する。
- **Rust → ワーカー**: `worker_bridge.rs` が `uv run ... python -m lectra_worker.main` を遅延起動。
  プロトコルは `worker/src/lectra_worker/main.py` 冒頭の docstring 参照
  （methods: `health | summarize | answer | embed | test_cloud`）。文字起こしは Rust から CrispASR を呼び出す。
  ワーカーの stdout はプロトコル専用。ログは stderr へ。ワーカーが落ちても録音は止めない設計を維持する。
- **バンドル**: `tauri.conf.json` の `resources` でワーカーと `shared/python` の `lectra_core` を同梱。
  ワーカーや lectra-core のファイル構成を変える場合はここも更新する。
- **データディレクトリ**: `LECTRA_DATA_DIR` → app_data_dir → `~/.lectra` の順。CWD 相対パスは使わない。
  上書き用の環境変数: `LECTRA_DATA_DIR`, `LECTRA_WORKER_DIR`, `LECTRA_WORKER_PROGRAM`, `LECTRA_WORKER_ARGS`, `LECTRA_UV`, `LECTRA_MODELS_DIR`。
- **i18n**: UI 文字列は `i18n.ts` の `ja` / `en` 両方に追加する（ハードコードしない）。
- **OS 差分**: macOS/Windows 両対応。OS 固有処理は `#[cfg(target_os = ...)]` で分岐し、もう一方の OS でもビルドが通ること。

## UI / デザインシステム（Serendie Design System）

`desktop/` および `server/web/` の UI を追加・変更する際は、**Serendie Design System**（`@serendie/ui`, `@serendie/design-token`）を使用する。

- **テーマ固定**: ルートは `<SerendieProvider lang={locale} colorTheme="tsutsuji" colorMode={theme}>` を使用し、`index.html` の `data-panda-theme="tsutsuji"` を維持する。
- **コンポーネント優先**: ボタン・入力・セレクト・タブ・スイッチ・ステップ・ラジオ・バッジ・バナー・プログレス等は `@serendie/ui` のコンポーネントを使用する（`desktop/` では [SerendieControls.tsx](./desktop/src/components/SerendieControls.tsx) の共通ラッパーを活用）。
- **フォントとアイコン**: `desktop/` の UI フォントは同梱の M PLUS 3、アイコンは Lucide（`SymIcon`）を使う。`server/web/` のアイコンは `@serendie/symbols` を使う。
- **Props 事前確認**: `@serendie/ui` コンポーネントを使う前は必ず Serendie MCP の `get-component-detail`（または型定義）で独自 Prop 名を確認する（例: `Button` は `variant` ではなく `styleType`、`Badge` は `styleColor`、`Select` は `value: string[]` / `onValueChange`、`Switch` は `onCheckedChange`）。
- **CSS レイヤーとトークン厳守**:
  - `app.css` 先頭の `@layer reset, base, tokens, recipes, utilities;` と `@import "@serendie/ui/styles.css";` の順序を変えない（Reset CSS は同梱済みのため自前リセットを追加しない）。
  - 色・余白・文字サイズ・角丸・枠線・影はすべて Serendie デザイントークン（`--colors-sd-system-*`, `--spacing-sd-system-*`, `--radii-sd-system-*`, `--shadows-sd-system-*`, `--font-sizes-sd-*` 等）経由のみ。hex / px の直書きは禁止（適切なトークンがない骨格幅等は `:root` に `sd` トークン由来のカスタム変数として分離定義する）。
- **例外ルール（Squircle 統一）**: Serendie 既定の正円・ピル型（`radius-full`）や通常の円弧角丸（`round`）ではなく、**Squircle**（`corner-shape: squircle;`）に統一する。
  - `app.css` の `@layer base` で全要素に `corner-shape: squircle;` を適用し、`@layer tokens` で `--radii-sd-system-dimension-radius-full` を `var(--radii-sd-system-dimension-radius-medium)` にオーバーライドして、ボタン・バッジ・スイッチ・ステップ番号など丸/ピル形状もすべて Squircle 化する。
  - `IconButton` は `shape="circle"` ではなく `shape="rectangle"` を使用する。
  - 新規にカード・ボタン・バッジ・ドット等を追加する際も、`border-radius: 50%` や `9999px` の正円/ピルではなく Squircle として見える `sd` 角丸トークン（小要素は `small`〜`medium`、中要素・ボタン・サブカードは `medium`〜`large`、カードは `extra-large`）を使用する。
- **等幅数字（Tabular Numerals）**: 録音時間・再生時刻・タイムスタンプ・日付・パーセンテージ・容量・件数・KPI・テーブル数値列など数字が並ぶ箇所には `.tabular-nums` / `.mono`（`font-variant-numeric: tabular-nums; font-feature-settings: "tnum" 1;`）を適用し、Serendie 既定の `palt` による数字のガタつきを防ぐ。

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
```

## 変更時のチェック

- TS 変更: `pnpm typecheck`
- Rust 変更: `cargo test`（`desktop/src-tauri`）。OS 固有コードを触ったら他 OS 側の cfg も目視確認
- ワーカー / lectra-core 変更: 該当パッケージの `uv run pytest`
- `shared/schema` 変更: desktop と server-web の両方に影響する。型と `v1/session.schema.json` を整合させる
- コミットは論理単位で小さく。既存履歴は `feat(desktop): ...` 形式の Conventional Commits

## やってはいけないこと

- `desktop/` から `server/` を import / 依存させる
- 原本（元音声・未編集 ASR リビジョン）を上書き・削除するコードパス
- ユーザー許可なしの外部ネットワーク送信、黙ったクラウドフォールバック
- 秘密情報（.env, トークン）や録音・モデルファイルのコミット（`.gitignore` 参照）
- UI での hex / px 直書き、`@serendie/ui` を無視した素のコントロール、各 UI の指定外のアイコンライブラリ、Squircle 以外の正円（`50%`）・ピル型（`9999px`）や `corner-shape: round` の新規追加
