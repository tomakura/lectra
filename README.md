# Lectra

講義を録音し、文字起こし・要約・検索・AI チャットを自分の PC 上で完結できるデスクトップアプリです。

![ホーム画面](docs/desktop-home.png)

## インストール

[Releases](https://github.com/tomakura/lectra/releases/latest) から、OS に合ったファイルをダウンロードしてください。

| OS | ファイル |
| --- | --- |
| Windows 11（x64） | `-setup.exe` / `.msi` |
| macOS 14.2 以降（Apple Silicon） | `.dmg` |
| Linux（x64 / ARM64） | `.deb` / `.rpm` / `.AppImage` |

- 初回設定で、文字起こしランタイム（CrispASR）とモデル（必要に応じてリアルタイム字幕モデル・内蔵 AI モデル）をダウンロードします。録音のみのプロファイルも選べます。
- **macOS で初めて開くとき**: 自己署名アプリのため初回は警告が出ます。「システム設定 > プライバシーとセキュリティ」下部の **「このまま開く」** を押してください。「壊れているため開けません」と表示される場合は、ターミナルで `xattr -cr /Applications/Lectra.app` を実行してから開いてください。
- **Linux**: Zoom 音声の収録には PulseAudio / PipeWire の `pactl`・`parec`（`pulseaudio-utils`）、X11 での Zoom ウィンドウ名取得には `wmctrl` が必要です。

### Arch Linux

`packaging/arch/PKGBUILD` で、配布している `.deb` を pacman のパッケージにしてインストールできます。

```sh
git clone https://github.com/tomakura/lectra.git
cd lectra/packaging/arch
makepkg -si
```

アプリ内更新は `.deb` 向けのため、Arch では使えません。更新するときは、`PKGBUILD` の `pkgver` を書き換えて `updpkgsums`（`pacman-contrib`）を実行してから、`makepkg -si` し直してください。

## できること

- **録音・ファイル取り込み**: Zoom 会議の音声やマイク入力を省容量の Ogg Opus で録音できます。既存の音声・動画ファイル（WAV / FLAC / MP3 / M4A / MP4 / MOV / OGG / AAC）の取り込みやドラッグ＆ドロップにも対応しています。
- **自動録音**: 有効にしておけば、Zoom 会議の開始・終了（短時間切断の自動再接続待機つき）や、時間割の授業時刻に合わせて自動で録音・停止します。
- **リアルタイム字幕・ライブ Q&A**: 録音中の発言をリアルタイムで字幕表示し、直近の字幕をもとにその場で質問できます。
- **文字起こし・原本不変の編集**: 時刻付きの文字起こしを PC 上（CrispASR / Cohere Transcribe 2.0）で生成します。時刻表示や波形をクリックして該当位置から再生でき、原本を保持したままインライン編集やリビジョン復元が可能です。
- **検索**: 全講義の文字起こしを横断検索できます（**Ctrl+K** / **⌘K**）。
- **要約**: 内蔵 AI（llama.cpp: Qwen 3.5 / Gemma 4）またはクラウド API で、講義要約・重要語句・課題/試験情報・復習問題・自由プロンプトの要約を生成します。各項目から根拠になった発言に戻れます。
- **AI チャット**: 科目内または全講義をまたいで質問できます。クラウド API 利用時は読み取り専用ツールで必要な講義を検索・参照して回答します。
- **エクスポート**: Markdown、SRT、WebVTT、TXT、CSV、JSON に対応しています（フィラー・繰り返し除去オプション付き）。
- **時間割連携**: 「コマあわせ」の時間割 JSON を読み込むことで、録音タイトルを自動で設定できます。オンライン授業の URL が登録されている授業では、開始前の自動参加や自動録音も設定できます。
- **その他**: 日本語 / 英語 UI、ダーク / ライトテーマ（既定ダーク）、データ保存先変更、ゴミ箱・音声保持期間の自動クリーンアップ、アプリ内自動更新に対応しています。

文字起こしと要約の精度は、音声の状態と使うモデルに依存します。重要な内容は元の発言で確認してください。

![文字起こし画面](docs/desktop-transcript.png)

![要約画面](docs/desktop-summary.png)

## 使い方

1. アプリを起動し、初回設定を進めます。
2. Zoom の会議に参加後、ホーム画面から録音を開始します（自動録音が有効の場合は自動で開始します）。既存の音声・動画ファイルをウィンドウへドロップして取り込むこともできます。
3. 録音・取り込み終了後、自動で生成された文字起こしと要約を確認します。

## プライバシー

- 録音・文字起こし・要約は PC 内に保存され、アカウント登録やクラウドなしで単体完結します。
- 自動録音・クラウド AI 送信は初期 OFF です。
- 要約・AI チャット・ライブ Q&A にクラウド API（OpenAI・Anthropic・Gemini・OpenRouter・Cerebras・カスタム OpenAI 互換）を選んだ場合、該当する講義テキストがそのサービスへ送信されます。API キーは OS のキーリング（Keychain / Credential Manager / Secret Service）に保存されます。
- アプリの更新確認は初期 ON（設定で OFF 可）です。GitHub Releases へ最新版を問い合わせるのみで、利用者のデータは送信しません。

## 開発

Node.js、pnpm、Rust、CMake（同梱 libopus のビルド用）、uv、[Tauri の開発環境](https://v2.tauri.app/start/prerequisites/) が必要です。

```sh
pnpm install
pnpm build:schema
pnpm --dir desktop tauri dev   # UI のみなら pnpm dev:desktop（別データ領域での起動は pnpm dev:desktop:isolated）
```

テスト:

```sh
pnpm typecheck
pnpm test:i18n
cargo test --manifest-path desktop/src-tauri/Cargo.toml
uv run --directory shared/python --extra dev pytest
uv run --directory desktop/worker --extra dev pytest
uv run --directory server --extra dev pytest
```

同期サーバー（任意・開発中。現在のデスクトップ UI からは未露出）:

```sh
docker compose -f server/docker-compose.yml up --build
```

仕様書: [AGENTS.md](AGENTS.md) / [docs/spec/](docs/spec/)

## ライセンス

[MIT](LICENSE)（[第三者ライセンス](THIRD_PARTY_NOTICES.md)）
