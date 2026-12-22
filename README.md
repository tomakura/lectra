# Lectra

講義を録音し、文字起こし・要約・検索を自分の PC 上で行うことができるデスクトップアプリです。

![ホーム画面](docs/desktop-home.png)

## インストール

[Releases](https://github.com/tomakura/lectra/releases/latest) から、OS に合ったファイルをダウンロードしてください。

| OS | ファイル |
| --- | --- |
| Windows 11（x64） | `-setup.exe` / `.msi` |
| macOS 14.2 以降（Apple Silicon） | `.dmg` |

初回設定時、文字起こしに使うモデルをダウンロードします。

## できること

- **録音**: Zoom の会議を検出し、ホーム画面から録音を始められます。
- **自動録音**: 有効にしておけば、Zoom の会議の開始に合わせて録音が始まります。
- **字幕表示**: 録音中の発言をリアルタイムで字幕表示します。
- **文字起こし**: 時刻付きの文字起こしを PC 上で生成します。時刻表示をクリックして、その位置から再生できます。
- **検索**: 全講義の文字起こしを横断検索できます（**Ctrl+K** / **⌘K**）。
- **要約**: 要点・課題・試験などの要約を生成します。各項目から、根拠になった発言に戻れます。
- **AI チャット**: 科目内の複数の講義をまたいで質問できます。
- **エクスポート**: Markdown、SRT、WebVTT、TXT、CSV、JSON に対応しています。
- **時間割連携**: 「コマあわせ」の時間割 JSON を読み込むことで、録音タイトルを自動で設定することができます。オンライン授業の URL が登録されている授業では、開始前の自動参加も設定できます。

文字起こしと要約の精度は、音声の状態と使うモデルに依存します。重要な内容は元の発言で確認してください。

![文字起こし画面](docs/desktop-transcript.png)

## 使い方

1. アプリを起動し、初回設定を進めます。
2. Zoom の会議に参加後、ホーム画面から録音を開始します。
   自動録音が有効の場合は、自動で録音が開始されます。
3. 録音終了後、自動で生成された文字起こしと要約を確認します。

## プライバシー

- 録音と文字起こしは PC 内に保存されます。
- 要約にクラウド API（OpenAI・Anthropic・Gemini・OpenRouter・Cerebras）を選んだ場合、講義のテキストがそのサービスへ送信されます。
- 同期サーバーを設定した場合、講義データがそのサーバーへ送信されます。

## 開発

Node.js、pnpm、Rust、uv、[Tauri の開発環境](https://v2.tauri.app/start/prerequisites/) が必要です。

```sh
pnpm install
pnpm build:schema
pnpm --dir desktop tauri dev   # UI だけなら pnpm dev:desktop
```

テスト:

```sh
pnpm typecheck
cargo test --manifest-path desktop/src-tauri/Cargo.toml
uv run --directory shared/python --extra dev pytest
uv run --directory desktop/worker --extra dev pytest
uv run --directory server --extra dev pytest
```

同期サーバー（任意）:

```sh
docker compose -f server/docker-compose.yml up --build
```

仕様書: [AGENTS.md](AGENTS.md) / [docs/spec/](docs/spec/)

## ライセンス

[MIT](LICENSE)（[第三者ライセンス](THIRD_PARTY_NOTICES.md)）
