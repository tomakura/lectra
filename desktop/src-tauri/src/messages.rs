//! Native messages also used by background jobs without a webview.
//! Keep stable identifiers and checked format arguments at each call site.
use std::fmt::Display;

macro_rules! messages {
    ($( $(#[$attr:meta])* $name:ident $(($($arg:ident),+))?, $ja:literal, $en:literal; )*) => {
        $(
            $(#[$attr])*
            pub(crate) fn $name(locale: &str $(, $($arg: impl Display),+)?) -> messages!(@result $($($arg),+)?) {
                match locale {
                    "en" => messages!(@text $en $($($arg),+)?),
                    _ => messages!(@text $ja $($($arg),+)?),
                }
            }
        )*
    };
    (@result) => { &'static str };
    (@result $($arg:ident),+) => { String };
    (@text $text:literal) => { $text };
    (@text $text:literal $($arg:ident),+) => { format!($text, $($arg = $arg),+) };
}

messages! {
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    zoom_unsupported,
        "Zoom 音声の取り込みはこの OS ではまだ対応していません",
        "Capturing Zoom audio is not supported on this OS yet";
    #[cfg(windows)]
    capture_zoom(pid, what, error),
        "Zoom 音声を取り込めません (pid {pid}): {what}: {error}",
        "Could not capture Zoom audio (pid {pid}): {what}: {error}";
    #[cfg(target_os = "linux")]
    pactl_missing(e),
        "pactl が見つかりません（PulseAudio / PipeWire の pulseaudio-utils が必要です）: {e}",
        "pactl not found (install pulseaudio-utils): {e}";
    #[cfg(target_os = "linux")]
    stream_missing,
        "Zoom の音声ストリームが見つかりません。Zoom 会議で音声に接続してから開始してください",
        "No Zoom audio stream found in PulseAudio/PipeWire; join meeting audio first";
    #[cfg(target_os = "linux")]
    parec_failed(e),
        "parec を起動できません（pulseaudio-utils が必要です）: {e}",
        "Could not start parec: {e}";
    duration_unknown,
        "音声長をヘッダから取得できませんでした。時間長は未確定（0）として登録し、ASR後に更新されます。",
        "Could not read the audio duration from the header. It is registered as unknown (0) and will be updated after transcription.";
    sample_unknown,
        "サンプルレート/チャンネル数をヘッダから取得できませんでした（0 = 不明）。",
        "Could not read the sample rate / channel count from the header (0 = unknown).";
    unsupported_engine(other),
        "未対応の要約エンジンです（{other}）",
        "Unsupported summary engine: {other}";
    question_length,
        "質問を1〜2,000文字で入力してください",
        "Enter a question of 1–2,000 characters";
    new_chat,
        "新しいチャット",
        "New Chat";
    start_capture(error),
        "録音を開始できませんでした: {error}",
        "Could not start audio capture: {error}";
    microphone_track(error),
        "マイクの別トラックを録音できません: {error}",
        "Own microphone track unavailable: {error}";
    stop_recording,
        "録音中は保存先を変更できません",
        "Stop recording before changing the location";
    wait_transcription,
        "文字起こし中は保存先を変更できません",
        "Wait for transcription to finish before changing the location";
    wait_downloads,
        "モデルのダウンロード中は保存先を変更できません",
        "Wait for model downloads to finish before changing the location";
    provider_missing,
        "クラウド API のプロバイダが設定されていません",
        "No cloud API provider configured";
    model_missing(model),
        "{model} がダウンロードされていません（設定 → 要約）",
        "{model} is not downloaded (Settings → Summaries)";
    invalid_model(model),
        "{model} は内蔵 AI で使えるモデルではありません",
        "{model} is not a built-in AI model";
    builtin_unsupported,
        "この OS では内蔵 AI を使えません",
        "Built-in AI is not available on this OS";
    model_id_missing,
        "クラウド API のモデル ID が設定されていません",
        "No cloud API model ID configured";
    endpoint_missing,
        "カスタムエンドポイントの Base URL が設定されていません（設定 → 要約）",
        "Custom endpoint Base URL is not configured (Settings → Summaries)";
    key_missing(provider),
        "{provider} の API キーが登録されていません（設定 → 要約）",
        "No API key saved for {provider} (Settings → Summaries)";
    prompt_missing,
        "カスタム要約の指示を入力してください。",
        "Enter instructions for the custom summary.";
    instructions_unsupported,
        "カスタム要約には指示に対応した AI 要約エンジンが必要です。",
        "Custom summaries require an AI summary engine that handles instructions.";
    no_speech,
        "要約できる発話がありません",
        "No speech available to summarize";
    citation_failed(error),
        "要約の引用検証に失敗しました: {error}",
        "Summary citation verification failed: {error}";
    zoom_missing,
        "Zoom が起動していません。Zoom を起動して会議に参加してから録音を開始してください",
        "Zoom is not running; start Zoom and join the meeting before recording";
    timetable_missing,
        "時間割が読み込まれていません",
        "No timetable loaded";
    url_missing,
        "時間割に登録されていない URL は開けません",
        "URL is not registered in the timetable";
    invalid_zoom,
        "有効な Zoom URL（https:// / zoommtg://）を入力してください",
        "Enter a valid Zoom URL (https:// or zoommtg://)";
    test_zoom_only,
        "テスト実行できるのは Zoom の URL（zoom.us / zoom.com / zoommtg://）のみです",
        "Tests can only run on Zoom URLs (zoom.us / zoom.com / zoommtg://)";
    recording_ended,
        "録音は終了しました",
        "The recording has ended";
    live_question_length,
        "質問を1〜1,000文字で入力してください",
        "Enter a question of 1–1,000 characters";
    wait_live,
        "文字起こしの表示をお待ちください",
        "Wait for live text";
    empty_answer,
        "AI の回答が空でした",
        "The AI returned an empty answer";
    provider_unsupported,
        "未対応のプロバイダまたは接続先です",
        "Unsupported provider or custom endpoint";
    url_required,
        "カスタムエンドポイントの Base URL を入力してください",
        "Base URL is required for custom endpoints";
    url_scheme,
        "Base URL は http:// または https:// で始まる有効な URL を入力してください",
        "Base URL must start with http:// or https://";
    no_key,
        "API キーが登録されていません",
        "No saved API key";
    connected,
        "接続しました",
        "Connected";
    mac_version(v),
        "ライブ文字起こし (Moonshine) には macOS 15 以降が必要です（現在 {v}）",
        "Live transcription (Moonshine) requires macOS 15+ (found {v})";
    intel_unsupported,
        "ライブ文字起こし (Moonshine) は Intel Mac に対応していません",
        "Live transcription (Moonshine) is not available on Intel Macs";
    platform_unsupported(os, arch),
        "ライブ文字起こし (Moonshine) は {os}/{arch} に対応していません",
        "Live transcription (Moonshine) is not available on {os}/{arch}";
    empty_key,
        "API キーが空です",
        "API key is empty";
    invalid_key,
        "API キーの形式が正しくありません",
        "Invalid API key format";
    save_key(e),
        "OS のキーストアに保存できませんでした: {e}",
        "Failed to save to the OS key store: {e}";
    read_key(e),
        "OS のキーストアを読めませんでした: {e}",
        "Failed to read from the OS key store: {e}";
    delete_key(e),
        "OS のキーストアから削除できませんでした: {e}",
        "Failed to delete from the OS key store: {e}";
    backup_copies,
        "OSのバックアップ（Time Machine / ファイル履歴など）や、ユーザーが書き出し・コピーしたファイルはこの操作では削除されません。",
        "Files in OS backups (Time Machine / File History, etc.) or files you exported or copied are not removed by this action.";
    export_copies,
        "exports/ などに書き出したファイルは自動削除されません。必要に応じて手動で削除してください。",
        "Files exported to exports/ or similar are not removed automatically. Delete them manually if needed.";
    sync_copy(target),
        "同期先 {target} 上のコピーは自動削除されません（自動削除なし）。必要であれば同期先で手動削除してください。",
        "Copies on sync target {target} are not removed automatically. Delete them manually on the target if needed.";
    trashed,
        "ソフト削除です。ローカルの音声・文字起こし・要約は保持され、復元できます。完全に消去するには完全削除を実行してください。",
        "Moved to trash. Local audio, transcripts, and summaries are kept and can be restored. Use permanent delete to erase them completely.";
    deleted,
        "完全削除しました。ローカルの音声・文字起こし・要約・ジョブ・未送信の同期キューを削除しました。",
        "Permanently deleted. Local audio, transcripts, summaries, jobs, and pending sync queue entries were removed.";
    absolute_path,
        "保存先は絶対パスで指定してください",
        "The location must be an absolute path";
    same_location,
        "今と同じ場所です",
        "That is already the current location";
    nested_location,
        "今の保存先の中や外側のフォルダは選べません",
        "Pick a folder that is not inside (or around) the current one";
    empty_folder,
        "空のフォルダを選んでください",
        "Pick an empty folder";
    network_location,
        "ネットワーク上のフォルダは保存先にできません。このパソコンか外付けドライブのフォルダを選んでください",
        "Recordings and the database cannot be kept on a network location. Pick a drive attached to this computer";
    unusable_location(error),
        "このフォルダは保存先にできません。別のドライブのフォルダを選んでください（{error}）",
        "This location cannot be used for storage. Pick another drive: {error}";
    copy_failed(error),
        "コピーに失敗しました（元のデータはそのままです）: {error}",
        "Copy failed, nothing was changed: {error}";
    invalid_class_url,
        "有効なオンライン授業 URL（https:// / http:// / zoommtg://）ではありません",
        "Not a valid online class URL (https:// / http:// / zoommtg://)";
    #[cfg(windows)]
    shell_failed(rc),
        "URL を開けませんでした (ShellExecuteW error {rc})",
        "Could not open URL (ShellExecuteW error {rc})";
    #[cfg(target_os = "macos")]
    open_failed(status),
        "URL を開けませんでした (/usr/bin/open exited with {status})",
        "Could not open URL (/usr/bin/open exited with {status})";
    zoom_meeting,
        "Zoom 会議",
        "Zoom Meeting";
}

#[cfg(test)]
mod tests {
    use crate::{auto_process, python_runtime, secrets};

    #[test]
    fn native_validation_uses_the_requested_language_and_preserves_parameters() {
        let reason =
            |locale| auto_process::auto_summary_block_reason_localized("demo-model", locale);
        assert_eq!(
            reason("en").as_deref(),
            Some("Unsupported summary engine: demo-model")
        );
        assert_eq!(
            reason("ja").as_deref(),
            Some("未対応の要約エンジンです（demo-model）")
        );
        assert_eq!(reason("auto"), reason("ja"));
        assert_eq!(
            secrets::set_api_key_localized("openai", "", "en").unwrap_err(),
            "API key is empty"
        );
        assert_eq!(
            secrets::set_api_key_localized("openai", "", "ja").unwrap_err(),
            "API キーが空です"
        );
        let issue = python_runtime::moonshine_platform_issue_localized(
            "macos",
            "aarch64",
            Some("14.2"),
            "en",
        );
        assert_eq!(
            issue.as_deref(),
            Some("Live transcription (Moonshine) requires macOS 15+ (found 14.2)")
        );
    }
}
