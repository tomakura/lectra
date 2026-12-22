# 文字起こし・モデル管理・内蔵 LLM・自動処理・オンボーディング

Lectra デスクトップの文字起こしエンジン（CrispASR / Moonshine）、モデル管理、内蔵 LLM（llama.cpp）、Python ランタイム、録音後の自動処理・ジョブ管理、および初回設定（オンボーディング）の仕様。

対象コード：`desktop/src-tauri/src/{asr_runtime.rs, crispasr_engine.rs, moonshine.rs, moonshine.py, moonshine-requirements.txt, model_manager.rs, python_runtime.rs, auto_process.rs, llm_runtime.rs}`、`desktop/src/components/{AsrRuntimePanel.tsx, ModelDownloaderPanel.tsx, QuantizationSelector.tsx, PythonRuntimeRow.tsx, SummaryEngineCard.tsx}`、`desktop/src/hooks/useLlmRuntime.ts`、`desktop/src/pages/{JobsPage.tsx, OnboardingPage.tsx}`

## 1. CrispASR ランタイムと文字起こし（`asr_runtime.rs`, `crispasr_engine.rs`）

### 配布・バリアント自動判定・導入
- 固定版 `CrispASR v0.8.61` を GitHub Releases から取得する（アプリ本体には同梱しない）。ASR のスタブ／フォールバックは持たず、失敗は失敗として明示する。
- 対応バリアント（全 9 種、サイズと SHA-256 固定）：
  - GPU：`windows-cuda13`、`windows-vulkan`、`macos-arm64`（Metal）、`linux-cuda13`、`linux-vulkan`
  - CPU：`windows-cpu`、`macos-x86_64`、`linux-cpu`、`linux-arm64`
- **自動判定**:
  - Windows x64 / Linux x64：`nvidia-smi`（15 秒タイムアウト）でドライバ `>= 580` かつ compute capability `>= 7.5` の GPU があれば CUDA 13、それ以外で Vulkan ローダー（`vulkan-1.dll` / `libvulkan.so.1`）があれば Vulkan、なければ CPU。
  - macOS arm64 は Metal、macOS x86_64 / Linux arm64 は CPU。
  - ユーザーは設定やオンボーディングで手動切替可能。Windows x64 は VC++ 再頒布可能パッケージ（`msvcp140.dll`, `vcruntime140_1.dll`, `vcomp140.dll`）を要求する。
- **導入と更新**: `<data_dir>/runtimes/crispasr-0.8.61/<variant>/` に導入する。OS の `curl` でダウンロードし、バイト数・SHA-256 を検証。`.zip` は Rust の `zip` クレート、`.tar.gz` は OS の `tar` で展開し、原子的リネームで切り替える（失敗・キャンセル時は旧導入を復元）。起動時に旧版のみ導入済みなら、直前のバリアントを引き継いで現行版を自動導入する（旧版ディレクトリは保持）。
- **自己テスト**: `--version`（全バリアント）および `--diagnostics`（GPU バリアントのみ、`cpu` 以外のデバイス登録を確認）を実行する。失敗しても別バリアントへ自動切替しない。

### サーバー運用・セグメント化・出所記録
- 遅延起動の常駐 HTTP サーバー：`crispasr --backend cohere_v2 -m <gguf> --server --host 127.0.0.1 --port <空きポート> -t <高性能コア数>`。
- API キーは起動ごとに UUIDv4 を生成し、CLI 引数ではなく環境変数 `CRISPASR_API_KEYS` で渡す。`GET /health`（最大 60 秒待機）で起動確認する。
- スレッド数は高性能コア数（Windows `EfficiencyClass` 最大コア、macOS `hw.perflevel0.physicalcpu`、Linux 最大周波数 95% 以上の物理コア）を指定する。
- リクエストは `Mutex` で直列化し、モデル・ランタイム変更時のみ再起動する。タイムアウトは音声長に応じて `60s + max(60s, estimated_ms / 2)`。
- プロセス後始末：Windows は `CREATE_NO_WINDOW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`、Unix はプロセスグループ `SIGKILL` に加え `crispasr-server.pid` で次回起動時の孤児プロセスも回収する。
- **セグメント化**: `POST /v1/audio/transcriptions`（`language: ja | en | auto`, `response_format=verbose_json`）の結果に対し、`segment.text` とタイムスタンプ付き `words` を整列（空白・句読点を保持）し、以下のいずれかで決定的に分割する。
  1. 語間無音 `>= 1.0 秒`
  2. 文末記号（`。！？!?`）の直後
  3. セグメント長 `>= 30.0 秒`
- 出所（provenance）：`runtime = crispasr-<version>/<variant>`、`model_revision = <quant>@<sha256先頭12桁>`。

## 2. リアルタイム字幕用ランタイム（Moonshine / Python）

### 分離 Python 環境（`python_runtime.rs`）
- システムの `PATH` や共有 `uv` キャッシュに依存せず、`<app_dir>` 配下に独立環境を構築する：
  - `moonshine-python-v1/`（リアルタイム字幕用、`moonshine-voice==0.1.6` 等をハッシュ固定・バイナリ限定で導入）
  - `worker-python-v1/`（要約・埋め込みワーカー用）
- PyPI から SHA-256 固定の `uv==0.9.18` wheel を取得し、`uv --no-config --no-cache --native-tls` で管理下 Python `3.12.12` と仮想環境を作成する。
- Moonshine 対応環境：macOS arm64 15.0 以降、Windows x64（VC++ 必須）、Linux x64 / arm64。Intel Mac・macOS 15 未満・Windows arm64 は非対応。

### Moonshine 実行（`moonshine.rs`, `moonshine.py`）
- 対応モデルは日本語ストリーミング専用の `moonshine-tiny-ja` と `moonshine-small-ja`。
- 8 ファイルをダウンロード後に全ファイル SHA-256 検証して配置する。Windows のネイティブライブラリが非 ASCII パスを ANSI 扱いする制約を回避するため、モデルディレクトリへ `os.chdir` してから `"."` としてロードする。
- `python -I -X utf8` 上の JSON-lines stdio IPC で常駐実行し、録音中の字幕プレビュー専用として使用する（保存音声や録音後の正式文字起こしとは独立）。

## 3. モデル管理（`model_manager.rs`, `ModelDownloaderPanel.tsx`, `QuantizationSelector.tsx`）

- カタログはすべて Hugging Face からの単一ファイル GGUF 直接ダウンロード（`HF_ENDPOINT` 上書き可、Apache 2.0、SHA-256 固定）。UI では量子化名だけでなく、ダウンロードサイズ・推定メモリ・精度指標を数値で提示する（出典が配布者計測であり第三者検証でない注記付き）。
- **ASR モデル（既定量子化 `q8_0`）**:
  - `cohere-transcribe-2.0`（2B、GPU バリアント推奨）：`q8_0` / `q6_k` / `q5_k` / `q4_k`
  - `cohere-transcribe-2.0-nano`（450M、CPU バリアント推奨）：`q8_0` / `q5_k` / `q4_k`
- **内蔵 LLM モデル（既定量子化 `q4_k_m`）**:
  - `qwen3.5-9b-gguf`（9B、`q8_0` / `q4_k_m` / `q3_k_m` / `q2_k`）
  - `qwen3.5-4b-gguf`（4B、`q8_0` / `q4_k_m` / `q3_k_m` / `q2_k`）
  - `gemma-4-e4b-gguf`（E4B、`q8_0` / `q4_k_m` / `q3_k_m` / `q2_k`）
  - `gemma-4-12b-gguf`（12B、`q5_k_m` / `q4_k_m` / `q3_k_m` / `q2_k`）
- **ダウンロードと検証**:
  - HTTPS（またはループバック HTTP）のみ許可。OS の `curl` で `.part` へストリーム保存しつつ逐次 SHA-256 計算し、空き容量（モデルサイズ + 512 MiB）を事前確認する。
  - 検証成功後に原子的リネームと `model.json`（v3）書き出しを行い、同ディレクトリ内の旧量子化・旧 MLX ファイルを掃除する。再ダウンロード失敗・キャンセル時は既存の有効モデルを復元する。
  - 自己テスト（`run_model_self_test`）：ASR モデルは 1 秒の 440 Hz テスト音声で CrispASR を検証する。LLM モデルの自己テストは未実装。

## 4. 内蔵 LLM ランタイム（`llm_runtime.rs`, `useLlmRuntime.ts`, `SummaryEngineCard.tsx`）

- 固定版 `llama.cpp`（build `b12977`）を GitHub Releases から取得する（全 8 バリアント：`windows-vulkan` / `windows-cpu` / `macos-arm64` / `macos-x86_64` / `linux-vulkan` / `linux-cpu` / `linux-vulkan-arm64` / `linux-arm64`）。
- 導入先：`<data_dir>/runtimes/llama.cpp-b12977/<variant>/`。モデルが存在してランタイム未導入なら初回利用時に自動導入する。
- **Vulkan → CPU 自動フォールバック**: Vulkan 版でモデル読み込みに失敗した場合、CPU 版を導入して再試行し、成功時は `current.json` に `fallback: true` を記録する。
- **サーバー起動**: `llama-server -m <model> --host 127.0.0.1 --port <空きポート> --api-key <uuid> -c 16384 --split-mode none --parallel 1 --reasoning off --no-webui`（`--split-mode none` で iGPU+dGPU 混在時の速度低下を防ぐ）。
- `GET /health` を最大 300 秒待機して起動確認する。`lectra-llm-idle` スレッドが 30 秒ごとに監視し、**10 分間未使用なら自動停止**して文字起こし用に GPU メモリを解放する。

## 5. 自動処理とジョブ管理（`auto_process.rs`, `JobsPage.tsx`）

- 録音終了またはファイル取り込み完了後、`auto_transcribe_after_recording` / `auto_transcribe_on_import` が ON ならバックグラウンドスレッド（`lectra-auto-process`）で文字起こし（CrispASR, `language="auto"`）を実行し、成功かつ `summary_engine != "none"` の場合のみ続けて要約（テンプレート `講義要約`）を実行する（`summary_engine == "none"` なら要約ジョブは作成しない。`embed` は実行しない）。
- 同一セッションの同時自動処理は `InFlight` ガードで 1 件に制限する。
- 要約が `extractive` へフォールバックした場合は、劣化出力を成功扱いしないためジョブを `Failed`（`result_ref` にはフォールバック要約を紐付け）として記録する。
- **ジョブ画面（`JobsPage.tsx`）**: 状態フィルタ（すべて / 実行中 / 成功 / 失敗）、実行中ジョブがある場合のみ 3 秒ポーリング、失敗した `asr`/`summarize` ジョブの再試行、実行中ジョブのキャンセル、複数試行のエラー履歴展開、完了ジョブの一括クリアに対応。

## 6. 初回設定・オンボーディング（`OnboardingPage.tsx`）

- 5 ステップのウィザード。進行状況を `localStorage`（`lectra.onboardingResume.v1`）に保存し、macOS 権限付与に伴うアプリ再起動後も途中から再開できる。
  1. **環境と権限**: macOS 権限確認、保存先、言語（`ja`/`en`）、テーマ（`light`/`dark`）、Zoom 自動録音設定。
  2. **CrispASR ランタイム**: ハードウェア自動判定とバリアント選択（ダウンロードはステップ 5）。
  3. **文字起こしモデル**: プロファイル（`local_standard` / `local_light` / `recording_only`）、量子化、リアルタイム字幕モデルの選択。`recording_only` は字幕・自動文字起こしを無効化しステップ 4 を飛ばす。
  4. **要約エンジン**: `builtin`（内蔵 AI + モデル選択）、`cloud`（プロバイダー・モデル・API キー）、`none` の選択。
  5. **一括ダウンロードと確認**: 選択済みの CrispASR / Python ワーカー / llama.cpp / モデルを一括導入し、任意の自己テストを実行する。
- 完了条件：`recording_only` はダウンロード不要で即時完了可能。それ以外は選択したランタイム・モデルの導入完了（クラウド選択時は API キー・モデル ID 設定済み）を必須とする。
