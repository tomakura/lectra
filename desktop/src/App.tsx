import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  Course,
  Job,
  RecordingState,
  SearchHit,
  SessionMetadata,
  Summary,
  TranscriptRevision,
} from "@lectra/schema";
import { Button, SerendieProvider, Toast, toaster } from "@serendie/ui";
import {
  AsrRuntimeDetection,
  AsrRuntimeStatus,
  AsrRuntimeVariant,
  DeletedSessionItem,
  LIVE_ASR_MODEL_ID,
  EnvironmentPrecheck,
  LocalSettingsState,
  ModelItem,
  PermissionActionResult,
  PrivacySettingsKind,
  RevisionInfo,
  SelfTestResult,
  SessionAudio,
  TimetableSummary,
  ZoomWindowStatus,
  desktopApi,
  isTauriRuntime,
  onJobProgressUpdated,
  onSessionProcessingUpdated,
  onSummaryProgress,
  GenerationProgress,
  onZoomAutoRecord,
  onZoomDetectionUpdated,
} from "./api/client";
import { Locale, resolveLocale, setAppLocale, useMessages } from "./i18n";
import { useTranslation } from "react-i18next";
import { BrandMark } from "./components/BrandMark";
import { CommandPalette } from "./components/CommandPalette";
import { LiveTranscriptPanel } from "./components/LiveTranscriptPanel";
import { RecordingElapsedClock } from "./components/RecordingMonitor";
import {
  DangerButton,
  DismissibleBanner,
  StatusBadge,
  SymIcon,
  SymbolName,
} from "./components/SerendieControls";
import { ChatPage } from "./pages/ChatPage";
import { ExportPage } from "./pages/ExportPage";
import { HomePage } from "./pages/HomePage";
import { JobsPage } from "./pages/JobsPage";
import { LibraryPage } from "./pages/LibraryPage";
import {
  OnboardingPage,
  clearOnboardingResumeState,
  readOnboardingResumeState,
} from "./pages/OnboardingPage";
import { SessionDetailPage } from "./pages/SessionDetailPage";
import { SettingsPage, SettingsTab } from "./pages/SettingsPage";
import { useAppUpdater } from "./hooks/useAppUpdater";
import { useLiveTranscript } from "./hooks/useLiveTranscript";

type PageId = "home" | "library" | "detail" | "export" | "chat" | "jobs" | "settings";

const moonshineOptions = [
  {
    value: "moonshine-tiny-ja",
    label: "Moonshine Tiny",
    bytes: 32_319_961,
    peakMemoryBytes: 120_000_000,
    cerPercent: 19.7,
  },
  {
    value: "moonshine-small-ja",
    label: "Moonshine Small",
    bytes: 121_803_780,
    peakMemoryBytes: 320_000_000,
    cerPercent: 17.2,
  },
];

const DEFAULT_SETTINGS: LocalSettingsState = {
  onboardingCompleted: false,
  language: "ja",
  theme: "light",
  aiProfile: "local_standard",
  cloudProvider: "openai",
  cloudModelId: "gpt-5.4-mini",
  cloudBaseUrl: "",
  cloudRequestsPerMinute: null,
  summaryEngine: "builtin",
  autoRecordZoom: false,
  zoomAutoFillTitle: true,
  zoomAutoStart: false,
  zoomAutoStop: true,
  timetableAutoStart: false,
  timetableAutoJoin: false,
  timetableAutoJoinLeadMinutes: 5,
  timetableAutoJoinExcludedCourses: [],
  zoomJoinAutoConfirm: true,
  zoomJoinMic: "mute",
  zoomJoinVideo: "off",
  zoomGraceSeconds: 30,
  captureMic: false,
  defaultAsrModel: "cohere-transcribe-2.0",
  liveAsrModel: LIVE_ASR_MODEL_ID,
  liveTranscriptionEnabled: true,
  autoTranscribeAfterRecording: true,
  autoTranscribeOnImport: true,
  defaultLlmModel: "qwen3.5-9b-gguf",
  asrTarget: "local",
  summaryTarget: "local",
  googleConnected: false,
  serverConnected: false,
  serverUrl: "",
  retentionDays: 365,
};

export const App: React.FC = () => {
  const [settingsReady, setSettingsReady] = useState(false);
  const [settings, setSettings] = useState<LocalSettingsState>(DEFAULT_SETTINGS);
  const [reopenedOnboarding, setReopenedOnboarding] = useState(
    () => Boolean(readOnboardingResumeState()?.reopened)
  );
  const [page, setPage] = useState<PageId>("home");
  const [theme, setTheme] = useState<"light" | "dark">("light");
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [noticeMsg, setNoticeMsg] = useState<string | null>(null);

  const [courses, setCourses] = useState<Course[]>([]);
  const [sessions, setSessions] = useState<SessionMetadata[]>([]);
  const [deletedSessions, setDeletedSessions] = useState<DeletedSessionItem[]>([]);
  const [selectedSessionId, setSelectedSessionId] = useState<string | null>(null);
  const [revisionInfos, setRevisionInfos] = useState<RevisionInfo[]>([]);
  const [activeRevision, setActiveRevision] = useState<TranscriptRevision | null>(null);
  const [summaries, setSummaries] = useState<Summary[]>([]);
  const [sessionAudio, setSessionAudio] = useState<SessionAudio | null>(null);
  const [audioLoading, setAudioLoading] = useState(false);
  const [summaryProgress, setSummaryProgress] = useState<GenerationProgress | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [transcribingSessionId, setTranscribingSessionId] = useState<string | null>(null);
  const transcribingSessionIdRef = useRef<string | null>(null);
  transcribingSessionIdRef.current = transcribingSessionId;
  const [generatingSummarySessionId, setGeneratingSummarySessionId] = useState<string | null>(null);
  const generatingSummarySessionIdRef = useRef<string | null>(null);
  generatingSummarySessionIdRef.current = generatingSummarySessionId;
  const [exportReturnPage, setExportReturnPage] = useState<"library" | "detail">("library");

  const [jobs, setJobs] = useState<Job[]>([]);
  const [recordingState, setRecordingState] = useState<RecordingState>("idle");
  const [recordingSessionId, setRecordingSessionId] = useState<string | null>(null);
  const liveActive = recordingState === "recording" || recordingState === "paused";
  const showLiveTranscript = liveActive && settings.liveTranscriptionEnabled;
  const liveTranscript = useLiveTranscript(showLiveTranscript);
  const [zoomReconnectPending, setZoomReconnectPending] = useState(false);
  const [elapsedBaseMs, setElapsedBaseMs] = useState(0);
  const [recordingStartedAtMs, setRecordingStartedAtMs] = useState<number | null>(null);
  const [seekMs, setSeekMs] = useState(0);

  const [standardModels, setModels] = useState<ModelItem[]>([]);
  const [pendingDownloads, setPendingDownloads] = useState<string[]>([]);
  const [startingRuntimeInstall, setStartingRuntimeInstall] = useState(false);
  const [precheck, setPrecheck] = useState<EnvironmentPrecheck>({
    platform_label: "Checking...",
    is_macos: false,
    recommended_tier_hint: "",
    models_dir: "",
    disk_free_gb: 0,
    audio_permission_ok: false,
    audio_capture_permission_ok: false,
    screen_recording_permission_ok: false,
    accessibility_permission_ok: false,
    zoom_sdk_ready: false,
    worker_available: false,
    recording_ready: true,
    transcription_ready: false,
  });
  const [permissionResults, setPermissionResults] = useState<
    Partial<Record<PrivacySettingsKind, PermissionActionResult>>
  >({});
  const [zoomStatus, setZoomStatus] = useState<ZoomWindowStatus | null>(null);
  const [timetableSummary, setTimetableSummary] = useState<TimetableSummary | null>(null);
  const [selfTestByModel, setSelfTestByModel] = useState<Record<string, SelfTestResult | undefined>>({});
  const [testingModelId, setTestingModelId] = useState<string | null>(null);

  const [asrRuntimeDetection, setAsrRuntimeDetection] = useState<AsrRuntimeDetection | null>(null);
  const [detectingAsrRuntime, setDetectingAsrRuntime] = useState(false);
  const [asrRuntimeDetectError, setAsrRuntimeDetectError] = useState<string | null>(null);
  const [asrRuntimeStatus, setAsrRuntimeStatus] = useState<AsrRuntimeStatus | null>(null);
  const [runningRuntimeSelfTest, setRunningRuntimeSelfTest] = useState(false);
  const [asrRuntimeActionError, setAsrRuntimeActionError] = useState<string | null>(null);

  const [searchQuery, setSearchQuery] = useState("");
  const [searchHits, setSearchHits] = useState<SearchHit[]>([]);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [settingsTabRequest, setSettingsTabRequest] = useState<{
    tab: SettingsTab;
    seq: number;
  } | null>(null);
  const updater = useAppUpdater();

  const detailReqId = useRef(0);
  const contentScrollRef = useRef<HTMLElement | null>(null);
  const selectedSessionIdRef = useRef<string | null>(null);
  const sessionsRef = useRef<SessionMetadata[]>([]);
  const sessionAudioId = useRef<string | null>(null);
  const audioReqId = useRef(0);
  const runtimePollTimer = useRef<number | null>(null);
  const elapsedBaseMsRef = useRef(0);
  const recordingSegmentStartRef = useRef<number | null>(null);
  const searchTimerRef = useRef<number | null>(null);
  const searchReqIdRef = useRef(0);
  const prevActiveJobIdsRef = useRef<Set<string>>(new Set());
  const retryingJobIdsRef = useRef<Set<string>>(new Set());
  const jobsReqIdRef = useRef(0);
  const { t: translate, i18n } = useTranslation();
  const locale = resolveLocale(i18n.resolvedLanguage ?? i18n.language);
  const t = useMessages();
  const waitingForZoom =
    zoomReconnectPending && settings.zoomAutoStart && settings.zoomAutoStop && recordingState === "paused";
  const showingSession = page === "detail" || page === "export";

  useLayoutEffect(() => {
    if (contentScrollRef.current) contentScrollRef.current.scrollTop = 0;
  }, [page]);

  useEffect(() => {
    document.documentElement.lang = locale;
  }, [locale]);

  useEffect(() => {
    selectedSessionIdRef.current = selectedSessionId;
  }, [selectedSessionId]);

  useEffect(() => {
    sessionsRef.current = sessions;
  }, [sessions]);

  const showToast = useCallback((title: string, type: "success" | "error" | "info" = "success") => {
    toaster.create({
      type,
      title,
      duration: type === "error" ? 4500 : 2800,
    });
  }, []);

  const showError = useCallback((err: unknown) => {
    setErrorMsg(err instanceof Error ? err.message : String(err));
  }, []);

  const [moonshineProgress, setMoonshineProgress] = useState<Record<string, number>>({});
  const [moonshineModels, setMoonshineModels] = useState<string[]>([]);
  useEffect(() => {
    let active = true;
    void desktopApi.moonshineModels().then((ids) => {
      if (active) setMoonshineModels(ids);
    }).catch(showError);
    return () => { active = false; };
  }, [showError]);

  const liveModels = moonshineOptions.map<ModelItem>(
    ({ value, label, bytes, peakMemoryBytes, cerPercent }) => {
      const installed = moonshineModels.includes(value);
      const progress = moonshineProgress[value];
      return {
        model_id: value,
        display_name: label,
        category: "asr",
        runtime: "Moonshine · CPU",
        recommended_profile: "",
        is_default_recommended: false,
        total_bytes: bytes,
        downloaded_bytes: Math.round(bytes * (progress ?? (installed ? 1 : 0))),
        progress: progress ?? (installed ? 1 : 0),
        state:
          progress !== undefined
            ? progress >= 1
              ? "verifying"
              : "downloading"
            : installed
              ? "installed"
              : "not_installed",
        selected_quantization: "quantized",
        available_quantizations: [
          {
            id: "quantized",
            label: t.models.moonshineQuant,
            approx_bytes: bytes,
            is_default: true,
            peak_memory_bytes: peakMemoryBytes,
            wer_percent: null,
            cer_percent: cerPercent,
            same_as_reference_percent: null,
            source_note: t.models.moonshineSource,
          },
        ],
      };
    }
  );

  const models = [...standardModels, ...liveModels];
  const missingAsrId = errorMsg?.match(/ASR model (\S+) is not installed: install the GGUF model first/)?.[1];
  const errorDescription = missingAsrId
    ? t.settings.missingAsrModel.replace("{model}", models.find((m) => m.model_id === missingAsrId)?.display_name ?? missingAsrId)
    : errorMsg?.includes("LECTRA_RUNTIME_MISSING") ? t.models.python.missing : errorMsg;

  const refreshPrecheck = useCallback(async () => {
    try {
      setPrecheck(await desktopApi.getEnvironmentPrecheck());
    } catch (err) {
      showError(err);
    }
  }, [showError]);

  // Permissions may have been changed in System Settings since the last check.
  useEffect(() => {
    if (!precheck.is_macos || page !== "settings") return;
    const recheck = () => void refreshPrecheck();
    recheck();
    window.addEventListener("focus", recheck);
    return () => window.removeEventListener("focus", recheck);
  }, [page, precheck.is_macos, refreshPrecheck]);

  const stopRuntimePolling = useCallback(() => {
    if (runtimePollTimer.current !== null) {
      window.clearInterval(runtimePollTimer.current);
      runtimePollTimer.current = null;
    }
  }, []);

  useEffect(() => stopRuntimePolling, [stopRuntimePolling]);

  const startRuntimePolling = useCallback(
    (expectSelfTest: boolean) => {
      stopRuntimePolling();
      let postInstallSelfTestPolls = 0;
      runtimePollTimer.current = window.setInterval(() => {
        void desktopApi
          .getAsrRuntimeStatus()
          .then((st) => {
            setAsrRuntimeStatus(st);
            const active =
              st.state === "downloading" || st.state === "verifying" || st.state === "extracting";
            if (active) {
              setRunningRuntimeSelfTest(false);
              return;
            }
            if (st.state === "installed" && expectSelfTest && st.self_test === null) {
              // Rust runs the post-install self-test right after flipping state to "installed".
              setRunningRuntimeSelfTest(true);
              postInstallSelfTestPolls += 1;
              if (postInstallSelfTestPolls < 160) {
                return;
              }
            }
            stopRuntimePolling();
            setRunningRuntimeSelfTest(false);
            if (st.state === "installed") {
              void refreshPrecheck();
            }
          })
          .catch((err) => {
            stopRuntimePolling();
            setRunningRuntimeSelfTest(false);
            setAsrRuntimeActionError(err instanceof Error ? err.message : String(err));
          });
      }, 400);
    },
    [refreshPrecheck, stopRuntimePolling]
  );

  const refreshAsrRuntime = useCallback(async () => {
    setDetectingAsrRuntime(true);
    setAsrRuntimeDetectError(null);
    const [detectRes, statusRes] = await Promise.allSettled([
      desktopApi.detectAsrRuntime(),
      desktopApi.getAsrRuntimeStatus(),
    ]);
    if (detectRes.status === "fulfilled") {
      setAsrRuntimeDetection(detectRes.value);
    } else {
      setAsrRuntimeDetectError(
        detectRes.reason instanceof Error ? detectRes.reason.message : String(detectRes.reason)
      );
    }
    if (statusRes.status === "fulfilled") {
      const st = statusRes.value;
      setAsrRuntimeStatus(st);
      if (st.state === "downloading" || st.state === "verifying" || st.state === "extracting") {
        startRuntimePolling(true);
      }
    }
    setDetectingAsrRuntime(false);
  }, [startRuntimePolling]);

  const handleInstallAsrRuntime = useCallback(
    async (variant?: AsrRuntimeVariant) => {
      setStartingRuntimeInstall(true);
      setAsrRuntimeActionError(null);
      setRunningRuntimeSelfTest(false);
      stopRuntimePolling();
      try {
        const st = await desktopApi.startAsrRuntimeInstall(variant);
        setAsrRuntimeStatus(st);
        const active =
          st.state === "downloading" || st.state === "verifying" || st.state === "extracting";
        if (active || (st.state === "installed" && st.self_test === null)) {
          if (!active) setRunningRuntimeSelfTest(true);
          startRuntimePolling(true);
        } else if (st.state === "installed") {
          void refreshPrecheck();
        }
      } catch (err) {
        setAsrRuntimeActionError(err instanceof Error ? err.message : String(err));
      } finally {
        setStartingRuntimeInstall(false);
      }
    },
    [refreshPrecheck, startRuntimePolling, stopRuntimePolling]
  );

  const handleCancelAsrRuntimeInstall = useCallback(async () => {
    setAsrRuntimeActionError(null);
    try {
      const st = await desktopApi.cancelAsrRuntimeInstall();
      setAsrRuntimeStatus(st);
      const active =
        st.state === "downloading" || st.state === "verifying" || st.state === "extracting";
      if (active) {
        startRuntimePolling(false);
      } else {
        stopRuntimePolling();
        setRunningRuntimeSelfTest(false);
      }
    } catch (err) {
      setAsrRuntimeActionError(err instanceof Error ? err.message : String(err));
    }
  }, [startRuntimePolling, stopRuntimePolling]);

  const handleRunAsrRuntimeSelfTest = useCallback(async () => {
    setAsrRuntimeActionError(null);
    setRunningRuntimeSelfTest(true);
    try {
      const report = await desktopApi.runAsrRuntimeSelfTest();
      const st = await desktopApi.getAsrRuntimeStatus().catch(() => null);
      setAsrRuntimeStatus((prev) => {
        const base = st ?? prev;
        return base ? { ...base, self_test: report } : base;
      });
    } catch (err) {
      setAsrRuntimeActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setRunningRuntimeSelfTest(false);
    }
  }, []);

  const refreshZoom = useCallback(async () => {
    try {
      setZoomStatus(await desktopApi.detectZoomMeeting());
    } catch {
      // Non-fatal: the Zoom state simply stays unknown until the next check
    }
  }, []);

  const refreshTimetable = useCallback(async () => {
    try {
      setTimetableSummary(await desktopApi.getTimetableSummary());
    } catch {
      // Non-fatal
    }
  }, []);

  const refreshDeletedSessions = useCallback(async () => {
    try {
      setDeletedSessions(await desktopApi.listDeletedSessions());
    } catch {
      // Non-fatal
    }
  }, []);

  const refreshCore = useCallback(async () => {
    try {
      const [c, s, j, r, activeId, m, del] = await Promise.all([
        desktopApi.listCourses(),
        desktopApi.listSessions(),
        desktopApi.listJobs(),
        desktopApi.getRecordingState(),
        desktopApi.getActiveRecordingSessionId(),
        desktopApi.listModels(),
        desktopApi.listDeletedSessions().catch(() => [] as DeletedSessionItem[]),
      ]);
      setCourses(c);
      setSessions(s);
      setDeletedSessions(del);
      setJobs(j);
      prevActiveJobIdsRef.current = new Set(
        j
          .filter((item) => item.status === "queued" || item.status === "running")
          .map((item) => item.job_id)
      );
      setRecordingState(r);
      setRecordingSessionId(r === "idle" ? null : activeId);
      setModels(m);
      setSelectedSessionId((prev) =>
        prev && s.some((x) => x.session_id === prev) ? prev : s[0]?.session_id ?? null
      );
    } catch (err) {
      showError(err);
    }
  }, [showError]);

  const previousLocaleRef = useRef(locale);
  useEffect(() => {
    if (previousLocaleRef.current === locale) return;
    previousLocaleRef.current = locale;
    if (isTauriRuntime()) return;
    void refreshCore();
    handleSearch(searchQuery);
    if (showingSession && selectedSessionId) {
      void loadSessionDetail(selectedSessionId, {
        preservePlayback: true,
        skipAudio: page === "export",
        revisionId: activeRevision?.revision_id,
      });
    }
  }, [locale, refreshCore]);

  const refreshJobsOnly = useCallback(async () => {
    const reqId = ++jobsReqIdRef.current;
    try {
      const nextJobs = await desktopApi.listJobs();
      if (jobsReqIdRef.current !== reqId) return;
      setJobs(nextJobs);
      const nextActive = new Set(
        nextJobs
          .filter((j) => j.status === "queued" || j.status === "running")
          .map((j) => j.job_id)
      );
      const finishedIds = [...prevActiveJobIdsRef.current].filter((id) => !nextActive.has(id));
      prevActiveJobIdsRef.current = nextActive;
      if (finishedIds.length > 0) {
        const failedJob = nextJobs.find(
          (j) =>
            finishedIds.includes(j.job_id) &&
            j.status === "failed" &&
            !retryingJobIdsRef.current.has(j.job_id) &&
            !(j.kind === "asr" && transcribingSessionIdRef.current === j.session_id) &&
            !(j.kind === "summarize" && generatingSummarySessionIdRef.current === j.session_id)
        );
        if (failedJob?.error) {
          setErrorMsg(failedJob.error);
        }
        const nextSessions = await desktopApi.listSessions();
        setSessions(nextSessions);
      }
    } catch (err) {
      showError(err);
    }
  }, [showError]);

  // Push-based Zoom window detection from Rust (eliminates redundant 5s frontend polling).
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void onZoomDetectionUpdated((status) => {
      setZoomStatus(status);
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // Automatic Zoom recordings start/stop in Rust: reflect them and tell the user what happened.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void onZoomAutoRecord((e) => {
      const msgs = t.zoomAuto;
      const ttMsgs = t.timetable;
      const isTimetable = e.source === "timetable";
      setZoomReconnectPending(!isTimetable && e.kind === "waiting_for_reconnect");
      if (e.kind === "error") {
        setErrorMsg(
          translate(isTimetable ? "timetable.autoError" : "zoomAuto.error", { message: e.message ?? "" })
        );
      } else if (e.kind === "joined") {
        setNoticeMsg(translate("timetable.autoJoined", { title: e.message ?? "" }));
      } else if (e.kind === "started") {
        elapsedBaseMsRef.current = 0;
        recordingSegmentStartRef.current = null;
        setElapsedBaseMs(0);
        setRecordingStartedAtMs(null);
        if (e.session_id) setSelectedSessionId(e.session_id);
        setNoticeMsg(
          translate(isTimetable ? "timetable.autoStarted" : "zoomAuto.started", { title: e.message ?? "" })
        );
      } else if (e.kind === "waiting_for_reconnect") {
        setNoticeMsg(null);
      } else {
        if (e.kind === "stopped") {
          elapsedBaseMsRef.current = 0;
          recordingSegmentStartRef.current = null;
          setElapsedBaseMs(0);
          setRecordingStartedAtMs(null);
        }
        if (isTimetable && e.kind === "stopped") {
          setNoticeMsg(ttMsgs.autoStopped);
        } else {
          setNoticeMsg(msgs[e.kind]);
        }
      }
      void refreshCore();
      void refreshZoom();
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [locale, t, refreshCore, refreshZoom]);

  // Load persisted settings before rendering main UI
  useEffect(() => {
    void (async () => {
      try {
        const loaded = await desktopApi.loadSettings();
        setSettings(loaded);
        setAppLocale(resolveLocale(loaded.language));
        setTheme(loaded.theme);
      } catch (err) {
        showError(err);
      } finally {
        setSettingsReady(true);
      }
      await refreshCore();
      void refreshPrecheck();
      void refreshAsrRuntime();
      void refreshZoom();
      void refreshTimetable();
    })();
  }, [refreshAsrRuntime, refreshCore, refreshPrecheck, refreshTimetable, refreshZoom, showError]);

  // Refresh timetable schedule once a minute while idle on Home (Zoom updates arrive via push event).
  useEffect(() => {
    if (!settings.onboardingCompleted || page !== "home" || recordingState !== "idle") return;
    const timer = window.setInterval(() => {
      void refreshTimetable();
    }, 60_000);
    return () => window.clearInterval(timer);
  }, [settings.onboardingCompleted, page, recordingState, refreshTimetable]);

  const loadSessionDetail = useCallback(
    async (
      sessionId: string | null,
      opts?: { preservePlayback?: boolean; skipAudio?: boolean; revisionId?: string }
    ) => {
      const preservePlayback = Boolean(opts?.preservePlayback);
      const skipAudio = Boolean(opts?.skipAudio);
      const reqId = ++detailReqId.current;
      if (!sessionId) {
        setRevisionInfos([]);
        setActiveRevision(null);
        setSummaries([]);
        sessionAudioId.current = null;
        audioReqId.current++;
        setSessionAudio(null);
        setAudioLoading(false);
        setDetailLoading(false);
        return;
      }
      if (!preservePlayback) {
        setDetailLoading(true);
        setRevisionInfos([]);
        setActiveRevision(null);
        setSummaries([]);
        if (!skipAudio) {
          sessionAudioId.current = null;
          setSessionAudio(null);
        }
      }
      // Audio is prepared independently only on Session Detail (never needed on Export).
      if (!skipAudio && sessionAudioId.current !== sessionId) {
        sessionAudioId.current = sessionId;
        const audioReq = ++audioReqId.current;
        setAudioLoading(true);
        void desktopApi
          .readSessionAudio(sessionId)
          .catch(() => null)
          .then((audio) => {
            if (audioReqId.current !== audioReq) return;
            if (!audio) sessionAudioId.current = null;
            setSessionAudio(audio);
            setAudioLoading(false);
          });
      }
      try {
        // Fetch lightweight revision metadata + summaries first, then load ONLY the active revision's segments.
        const [infos, sums] = await Promise.all([
          desktopApi.listRevisionInfos(sessionId),
          desktopApi.listSummaries(sessionId),
        ]);
        if (detailReqId.current !== reqId) return;
        setRevisionInfos(infos);
        setSummaries(sums);

        const sessionMeta = sessionsRef.current.find((s) => s.session_id === sessionId);
        const targetRevId =
          opts?.revisionId ??
          (sessionMeta?.current_revision_id &&
          infos.some((i) => i.revision_id === sessionMeta.current_revision_id)
            ? sessionMeta.current_revision_id
            : infos[infos.length - 1]?.revision_id ?? null);

        if (targetRevId) {
          const rev = await desktopApi.getRevision(targetRevId);
          if (detailReqId.current !== reqId) return;
          setActiveRevision(rev);
        } else {
          setActiveRevision(null);
        }
      } catch (err) {
        if (detailReqId.current === reqId) showError(err);
      } finally {
        if (detailReqId.current === reqId) setDetailLoading(false);
      }
    },
    [showError]
  );

  // Live summary generation progress for the open session.
  useEffect(() => {
    if (!generatingSummarySessionId) return;
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void onSummaryProgress((sessionId, _templateId, progress) => {
      if (selectedSessionIdRef.current === sessionId) setSummaryProgress(progress);
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [generatingSummarySessionId]);

  // Subscribe to backend session/job processing updates and refresh active session without interrupting playback.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let unlistenProgress: (() => void) | null = null;
    let disposed = false;
    void onSessionProcessingUpdated((sessionId) => {
      void refreshJobsOnly();
      void desktopApi.listSessions().then(setSessions).catch(() => {});
      if (showingSession && selectedSessionIdRef.current === sessionId) {
        void loadSessionDetail(sessionId, {
          preservePlayback: true,
          skipAudio: page === "export",
        });
      }
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    void onJobProgressUpdated(() => {
      void refreshJobsOnly();
    }).then((fn) => {
      if (disposed) fn();
      else unlistenProgress = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
      unlistenProgress?.();
    };
  }, [loadSessionDetail, page, refreshJobsOnly, showingSession]);

  useEffect(() => {
    if (showingSession) {
      void loadSessionDetail(selectedSessionId, { skipAudio: page === "export" });
    }
  }, [selectedSessionId, loadSessionDetail, showingSession, page]);

  // Track recording time anchor only on state transitions (clock ticks live inside RecordingElapsedClock).
  useEffect(() => {
    if (recordingState === "idle") {
      elapsedBaseMsRef.current = 0;
      recordingSegmentStartRef.current = null;
      setElapsedBaseMs(0);
      setRecordingStartedAtMs(null);
      return;
    }
    if (recordingState === "recording") {
      const startedAt = Date.now();
      recordingSegmentStartRef.current = startedAt;
      setRecordingStartedAtMs(startedAt);
      return () => {
        if (recordingSegmentStartRef.current !== null) {
          elapsedBaseMsRef.current += Math.max(0, Date.now() - recordingSegmentStartRef.current);
          recordingSegmentStartRef.current = null;
          setElapsedBaseMs(elapsedBaseMsRef.current);
          setRecordingStartedAtMs(null);
        }
      };
    }
  }, [recordingState]);

  // Windows only: rechecked on focus, so the notice goes away after installing.
  const [vcRuntimeMissing, setVcRuntimeMissing] = useState(false);
  useEffect(() => {
    const check = () => void desktopApi.vcRuntimeMissing().then(setVcRuntimeMissing).catch(() => {});
    check();
    window.addEventListener("focus", check);
    return () => window.removeEventListener("focus", check);
  }, []);

  // Moonshine only transcribes Japanese: first-run setup in English uses Cohere Nano instead.
  const replacedLiveModel = useRef<string | undefined>(undefined);
  const persistSettings = async (patch: Partial<LocalSettingsState>) => {
    const next = { ...settings, ...patch };
    if (patch.liveAsrModel !== undefined) replacedLiveModel.current = undefined;
    if (patch.language && !settings.onboardingCompleted) {
      if (patch.language === "en" && next.liveAsrModel.startsWith("moonshine-")) {
        replacedLiveModel.current = next.liveAsrModel;
        next.liveAsrModel = "cohere-transcribe-2.0-nano";
      } else if (patch.language === "ja" && replacedLiveModel.current) {
        next.liveAsrModel = replacedLiveModel.current;
        replacedLiveModel.current = undefined;
      }
    }
    setSettings(next);
    if (patch.language) setAppLocale(resolveLocale(patch.language));
    if (patch.theme) setTheme(patch.theme);
    try {
      const saved = await desktopApi.saveSettings(next);
      setSettings(saved);
    } catch (err) {
      showError(err);
    }
  };

  const handleRequestMicPermission = async () => {
    try {
      const res = await desktopApi.requestMicrophonePermission();
      setPermissionResults((prev) => ({ ...prev, microphone: res }));
      await refreshPrecheck();
    } catch (err) {
      showError(err);
    }
  };

  const handleRequestAudioCapturePermission = async () => {
    try {
      const res = await desktopApi.requestAudioCapturePermission();
      setPermissionResults((prev) => ({ ...prev, audio_capture: res }));
      await refreshPrecheck();
    } catch (err) {
      showError(err);
    }
  };

  const handleRequestScreenRecordingPermission = async () => {
    try {
      const res = await desktopApi.requestScreenRecordingPermission();
      setPermissionResults((prev) => ({ ...prev, screen_recording: res }));
      await refreshPrecheck();
    } catch (err) {
      showError(err);
    }
  };

  const handleRequestAccessibilityPermission = async () => {
    try {
      const res = await desktopApi.requestAccessibilityPermission();
      setPermissionResults((prev) => ({ ...prev, accessibility: res }));
      await refreshPrecheck();
    } catch (err) {
      showError(err);
    }
  };

  const handleOpenPrivacySettings = async (kind: PrivacySettingsKind) => {
    try {
      await desktopApi.openPrivacySettings(kind);
    } catch (err) {
      showError(err);
    }
  };

  const handleSearch = (q: string) => {
    setSearchQuery(q);
    if (searchTimerRef.current !== null) {
      window.clearTimeout(searchTimerRef.current);
      searchTimerRef.current = null;
    }
    const reqId = ++searchReqIdRef.current;
    if (!q.trim()) {
      setSearchHits([]);
      return;
    }
    searchTimerRef.current = window.setTimeout(() => {
      void desktopApi
        .searchFulltext(q)
        .then((hits) => {
          if (searchReqIdRef.current === reqId) setSearchHits(hits);
        })
        .catch((err) => {
          if (searchReqIdRef.current === reqId) showError(err);
        });
    }, 180);
  };

  useEffect(() => {
    return () => {
      if (searchTimerRef.current !== null) {
        window.clearTimeout(searchTimerRef.current);
      }
    };
  }, []);

  const handleOpenSession = (sessionId: string, jumpMs = 0) => {
    if (liveActive && recordingSessionId === sessionId) {
      return;
    }
    setSelectedSessionId(sessionId);
    setSeekMs(jumpMs);
    setPage("detail");
  };

  const handleOpenExport = (sessionId: string, returnTo: "library" | "detail") => {
    setSelectedSessionId(sessionId);
    setExportReturnPage(returnTo);
    setPage("export");
  };

  const handleUpdateSessionMetadata = async (
    sessionId: string,
    patch: { title?: string; courseId?: string | null }
  ) => {
    if (patch.title !== undefined && !patch.title.trim()) return;
    setErrorMsg(null);
    try {
      const updated = await desktopApi.updateSessionMetadata(sessionId, patch);
      setSessions((prev) => prev.map((s) => (s.session_id === sessionId ? updated : s)));
      if (patch.courseId !== undefined && patch.title === undefined) {
        showToast(t.detail.courseUpdated);
      }
    } catch (err) {
      showError(err);
    }
  };

  const handleRenameSession = async (sessionId: string, title: string) => {
    await handleUpdateSessionMetadata(sessionId, { title });
  };

  const handleDownloadModel = (
    modelId: string,
    quantization?: string,
    sourceUrl?: string,
    expectedSha256?: string
  ) => {
    if (pendingDownloads.includes(modelId)) return;
    setPendingDownloads((ids) => [...ids, modelId]);
    setErrorMsg(null);
    const started = () => setPendingDownloads((ids) => ids.filter((id) => id !== modelId));
    if (modelId.startsWith("moonshine-")) {
      const update = (progress: number) => setMoonshineProgress((prev) => ({ ...prev, [modelId]: progress }));
      update(0);
      void desktopApi.downloadMoonshine(modelId, update)
        .then(() => desktopApi.moonshineModels())
        .then(setMoonshineModels)
        .catch((err) => { if (String(err) !== "cancelled") showError(err); })
        .finally(() => {
          setMoonshineProgress((prev) => {
            const next = { ...prev };
            delete next[modelId];
            return next;
          });
          started();
        });
      return;
    }
    desktopApi.startModelDownload(
      modelId,
      (updated) => {
        const target = updated.find((model) => model.model_id === modelId);
        if (target) {
          setModels((current) => current.some((model) => model.model_id === modelId)
            ? current.map((model) => model.model_id === modelId ? target : model)
            : [...current, target]);
        }
        started();
      },
      (msg) => { setErrorMsg(msg); started(); },
      quantization,
      sourceUrl,
      expectedSha256
    );
  };

  const modelActions = {
    onCancelDownload: async (id: string) => {
      try {
        if (id.startsWith("moonshine-")) {
          await desktopApi.manageMoonshine(id, "cancel");
          return;
        }
        setModels(await desktopApi.cancelModelDownload(id));
      } catch (err) {
        showError(err);
      }
    },
    onVerifyModel: async (id: string) => {
      try {
        if (id.startsWith("moonshine-")) {
          await desktopApi.manageMoonshine(id, "verify");
          setNoticeMsg(t.settings.moonshineVerified);
          return;
        }
        setModels(await desktopApi.verifyModel(id));
      } catch (err) {
        showError(err);
      }
    },
    onDeleteModel: async (id: string) => {
      try {
        if (id.startsWith("moonshine-")) {
          await desktopApi.manageMoonshine(id, "delete");
          setMoonshineModels((ids) => ids.filter((item) => item !== id));
          setSelfTestByModel((prev) => ({ ...prev, [id]: undefined }));
          return;
        }
        setModels(await desktopApi.deleteModel(id));
      } catch (err) {
        showError(err);
      }
    },
  };

  const handleDownloadPreset = (modelIds: string[], quantizations?: Record<string, string>) => {
    for (const id of modelIds) {
      const target = models.find((m) => m.model_id === id);
      const quantization = quantizations?.[id];
      if (target && target.state !== "downloading" && target.state !== "verifying" &&
          (target.state !== "installed" || (quantization && quantization !== target.selected_quantization))) {
        handleDownloadModel(id, quantizations?.[id]);
      }
    }
  };

  // Derive recommended ASR model from the installed variant (if any) or detected hardware.
  const recommendedAsrModelId: string | null = (() => {
    if (asrRuntimeStatus?.state === "installed" && asrRuntimeStatus.variant && asrRuntimeDetection) {
      const installedInfo = asrRuntimeDetection.variants.find(
        (v) => v.variant === asrRuntimeStatus.variant
      );
      if (installedInfo) {
        return installedInfo.gpu ? "cohere-transcribe-2.0" : "cohere-transcribe-2.0-nano";
      }
    }
    return asrRuntimeDetection?.recommended_model_id ?? null;
  })();

  const handleSelfTestModel = async (modelId: string) => {
    setTestingModelId(modelId);
    setErrorMsg(null);
    try {
      const start = performance.now();
      const res = modelId.startsWith("moonshine-")
        ? await desktopApi.manageMoonshine(modelId, "test").then(() => ({
            model_id: modelId, ok: true, message: t.settings.moonshineVerified,
            elapsed_ms: Math.round(performance.now() - start),
          }))
        : await desktopApi.runModelSelfTest(modelId);
      setSelfTestByModel((prev) => ({ ...prev, [modelId]: res }));
    } catch (err) {
      showError(err);
    } finally {
      setTestingModelId(null);
    }
  };

  // Global Ctrl+K / Cmd+K shortcut for quick search & navigation palette
  useEffect(() => {
    if (!settings.onboardingCompleted || reopenedOnboarding) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPaletteOpen((open) => !open);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [settings.onboardingCompleted, reopenedOnboarding]);

  const handlePauseRecording = useCallback(async () => {
    try {
      setRecordingState(await desktopApi.pauseRecording());
    } catch (err) {
      showError(err);
    }
  }, [showError]);

  const handleResumeRecording = useCallback(async () => {
    try {
      setRecordingState(await desktopApi.resumeRecording());
    } catch (err) {
      showError(err);
    }
  }, [showError]);

  const handleStopRecording = useCallback(async () => {
    try {
      const totalElapsed =
        elapsedBaseMsRef.current +
        (recordingSegmentStartRef.current !== null
          ? Math.max(0, Date.now() - recordingSegmentStartRef.current)
          : 0);
      await desktopApi.stopRecording(totalElapsed);
      setZoomReconnectPending(false);
      elapsedBaseMsRef.current = 0;
      recordingSegmentStartRef.current = null;
      setElapsedBaseMs(0);
      setRecordingStartedAtMs(null);
      await refreshCore();
      showToast(t.home.recordingSaved, "success");
    } catch (err) {
      showError(err);
    }
  }, [refreshCore, showError, showToast, t.home.recordingSaved]);

  // 1. Minimal boot splash
  const vcRuntimeNotice = vcRuntimeMissing ? (
    <section className="card-accent stack-xs" role="alert">
      <span className="section-label">{t.common.vcRuntimeRequired}</span>
      <span>
        {t.common.vcRuntimeLinkBefore}
        <a
          href="#"
          onClick={(e) => {
            e.preventDefault();
            void desktopApi.openVcRuntimeDownload().catch(showError);
          }}
        >
          {t.common.vcRuntimeLink}
        </a>
        {t.common.vcRuntimeLinkAfter}
      </span>
    </section>
  ) : null;

  if (!settingsReady) {
    return (
      <SerendieProvider lang={locale} colorTheme="tsutsuji" colorMode={theme}>
        <div className="boot-splash">
          <div className="boot-splash-inner">
            <BrandMark size="lg" />
            <div className="brand-title">Lectra</div>
          </div>
        </div>
      </SerendieProvider>
    );
  }

  // 2. Dedicated full-screen onboarding BEFORE main UI
  if (!settings.onboardingCompleted || reopenedOnboarding) {
    return (
      <SerendieProvider lang={locale} colorTheme="tsutsuji" colorMode={theme}>
        <div className="onboarding-shell">
          <header className="onboarding-header">
            <div className="topbar-title">{t.onboarding.title}</div>
          </header>

          <main className="onboarding-body">
            <div className="onboarding-container">
              {vcRuntimeNotice}
              {errorMsg && (
                <DismissibleBanner
                  type="error"
                  title={translate("common.error")}
                  description={errorDescription ?? ""}
                  icon="alert-circle"
                  onDismiss={() => setErrorMsg(null)}
                />
              )}

              <OnboardingPage
                locale={locale}
                pendingDownloads={pendingDownloads}
                startingRuntimeInstall={startingRuntimeInstall}
                zoomCaptureSupported={zoomStatus?.audio_capture_supported ?? false}
                theme={theme}
                precheck={precheck}
                models={models}
                settings={settings}
                selfTestByModel={selfTestByModel}
                testingModelId={testingModelId}
                permissionResults={permissionResults}
                asrRuntimeDetection={asrRuntimeDetection}
                detectingAsrRuntime={detectingAsrRuntime}
                asrRuntimeDetectError={asrRuntimeDetectError}
                asrRuntimeStatus={asrRuntimeStatus}
                runningRuntimeSelfTest={runningRuntimeSelfTest}
                asrRuntimeActionError={asrRuntimeActionError}
                recommendedAsrModelId={recommendedAsrModelId}
                onDetectAsrRuntime={() => void refreshAsrRuntime()}
                onInstallAsrRuntime={(variant) => void handleInstallAsrRuntime(variant)}
                onCancelAsrRuntimeInstall={() => void handleCancelAsrRuntimeInstall()}
                onRunAsrRuntimeSelfTest={() => void handleRunAsrRuntimeSelfTest()}
                onChangeLocale={(l) => void persistSettings({ language: l })}
                onChangeTheme={(th) => void persistSettings({ theme: th })}
                onRefreshPrecheck={() => void refreshPrecheck()}
                onRequestMicPermission={() => void handleRequestMicPermission()}
                onRequestAudioCapturePermission={() => void handleRequestAudioCapturePermission()}
                onRequestScreenRecordingPermission={() =>
                  void handleRequestScreenRecordingPermission()
                }
                onRequestAccessibilityPermission={() =>
                  void handleRequestAccessibilityPermission()
                }
                onOpenPrivacySettings={(k) => void handleOpenPrivacySettings(k)}
                onDownloadPreset={handleDownloadPreset}
                onSelfTestModel={(id) => void handleSelfTestModel(id)}
                onUpdateSettings={(patch) => void persistSettings(patch)}
                onCloseReopen={
                  settings.onboardingCompleted
                    ? () => {
                        clearOnboardingResumeState();
                        setReopenedOnboarding(false);
                      }
                    : undefined
                }
                onComplete={async () => {
                  try {
                    const saved = await desktopApi.completeOnboarding();
                    clearOnboardingResumeState();
                    setSettings(saved);
                    setReopenedOnboarding(false);
                    setPage("home");
                  } catch (err) {
                    showError(err);
                  }
                }}
              />
            </div>
          </main>
        </div>
      </SerendieProvider>
    );
  }

  // 3. Main 7-screen workspace
  const selectedSession = sessions.find((s) => s.session_id === selectedSessionId) ?? null;
  const recordingSession = recordingSessionId
    ? sessions.find((s) => s.session_id === recordingSessionId) ?? null
    : null;

  const navItems: { id: PageId; label: string; icon: SymbolName; badge?: number }[] = [
    { id: "home", label: t.nav.home, icon: "home" },
    { id: "library", label: t.nav.library, icon: "book-open", badge: sessions.length },
    { id: "chat", label: t.nav.chat, icon: "chat-circle" },
    {
      id: "jobs",
      label: t.nav.jobs,
      icon: "activity",
      badge: jobs.filter((j) => j.status === "queued" || j.status === "running").length || undefined,
    },
    { id: "settings", label: t.nav.settings, icon: "gear" },
  ];

  const topbarLabel =
    page === "detail"
      ? t.nav.detail
      : page === "export"
        ? t.nav.export
        : navItems.find((n) => n.id === page)?.label;

  return (
    <SerendieProvider lang={locale} colorTheme="tsutsuji" colorMode={theme}>
      <div className="app-shell">
        <aside className="sidebar" aria-label="Primary navigation">
          <nav className="nav-list">
            {navItems.map((item) => {
              const active =
                page === item.id ||
                (item.id === "library" && (page === "detail" || page === "export"));
              return (
                <button
                  key={item.id}
                  type="button"
                  className={`nav-item ${item.id === "settings" ? "nav-settings" : ""} ${active ? "active" : ""}`}
                  onClick={() => setPage(item.id)}
                  aria-current={active ? "page" : undefined}
                >
                  <SymIcon name={item.icon} size="sm" />
                  <span className="nav-label">{item.label}</span>
                  {item.badge !== undefined && (
                    <StatusBadge size="small" tone={active ? "primary" : "neutral"} tabular>
                      {item.badge}
                    </StatusBadge>
                  )}
                </button>
              );
            })}
          </nav>

          {settings.serverUrl && (
            <div className="sidebar-footer">
              <div className="muted sidebar-footer-text mono">{settings.serverUrl}</div>
            </div>
          )}
        </aside>

        <div className="main-column">
          <header className="topbar">
            <div className="topbar-title">
              <span>{topbarLabel}</span>
            </div>
            <div className="topbar-actions">
              <button
                type="button"
                className="topbar-search-trigger"
                onClick={() => setPaletteOpen(true)}
                aria-label={t.palette.title}
              >
                <SymIcon name="magnifying-glass" size="xs" className="sd-icon-muted" />
                <span>{t.palette.trigger}</span>
                <kbd className="kbd-key">{precheck.is_macos ? "⌘K" : "Ctrl+K"}</kbd>
              </button>
            </div>
          </header>

          {recordingState !== "idle" && page !== "home" && (
            <div className="mini-recorder-bar" role="region" aria-label={t.home.recorderTitle}>
              <div className="row-md">
                <StatusBadge
                  tone={recordingState === "recording" ? "negative" : "notice"}
                  size="small"
                  pulse={recordingState === "recording"}
                >
                  {waitingForZoom
                    ? t.zoomAuto.reconnecting
                    : recordingState === "recording"
                      ? t.status.recording
                      : t.status.paused}
                </StatusBadge>
                <RecordingElapsedClock
                  recordingState={recordingState}
                  elapsedBaseMs={elapsedBaseMs}
                  startedAtMs={recordingStartedAtMs}
                  className="mini-recorder-time mono tabular-nums"
                />
                {(recordingSession ?? selectedSession) && (
                  <span className="muted mini-recorder-title">
                    {(recordingSession ?? selectedSession)!.title}
                  </span>
                )}
              </div>
              <div className="row">
                {recordingState === "recording" ? (
                  <Button
                    styleType="outlined"
                    size="small"
                    leftIcon={<SymIcon name="pause" size="xs" />}
                    onClick={() => void handlePauseRecording()}
                  >
                    {t.home.pauseRec}
                  </Button>
                ) : (
                  !waitingForZoom && (
                    <Button
                      styleType="filled"
                      size="small"
                      leftIcon={<SymIcon name="play" size="xs" />}
                      onClick={() => void handleResumeRecording()}
                    >
                      {t.home.resumeRec}
                    </Button>
                  )
                )}
                <DangerButton
                  size="small"
                  leftIcon={<SymIcon name="stop" size="xs" />}
                  onClick={() => void handleStopRecording()}
                >
                  {waitingForZoom ? t.home.saveNow : t.home.stopRec}
                </DangerButton>
                <Button styleType="ghost" size="small" onClick={() => setPage("home")}>
                  {t.nav.home}
                </Button>
              </div>
            </div>
          )}

          <main ref={contentScrollRef} className="content-scroll">
            <div className="content-inner">
              {vcRuntimeNotice}
              {errorMsg && (
                <DismissibleBanner
                  type="error"
                  title={translate("common.error")}
                  description={errorDescription ?? ""}
                  icon="alert-circle"
                  onDismiss={() => setErrorMsg(null)}
                />
              )}

              {waitingForZoom && (
                <DismissibleBanner
                  type="information"
                  title={t.zoomAuto.reconnecting}
                  description={translate("zoomAuto.reconnectingDescription", { seconds: settings.zoomGraceSeconds })}
                  icon="clock"
                />
              )}

              {noticeMsg && !waitingForZoom && (
                <DismissibleBanner
                  type="information"
                  title={translate("common.notice")}
                  description={noticeMsg}
                  icon="check-circle"
                  onDismiss={() => setNoticeMsg(null)}
                />
              )}

          <div key={page} className="page-transition">
          {page === "home" && (
            <HomePage
              locale={locale}
              courses={courses}
              sessions={sessions}
              jobs={jobs}
              recordingState={recordingState}
              recordingSessionId={recordingSessionId}
              waitingForZoom={waitingForZoom}
              elapsedBaseMs={elapsedBaseMs}
              recordingStartedAtMs={recordingStartedAtMs}
              livePanel={showLiveTranscript && (
                <LiveTranscriptPanel
                  key={liveTranscript.snapshot?.session_id ?? "pending"}
                  locale={locale}
                  snapshot={liveTranscript.snapshot}
                  error={liveTranscript.error}
                  paused={recordingState === "paused"}
                  model={models.find((model) => model.model_id === settings.liveAsrModel)}
                  startingDownload={pendingDownloads.includes(settings.liveAsrModel)}
                  onDownload={() => handleDownloadModel(settings.liveAsrModel)}
                  onCancelDownload={() => void modelActions.onCancelDownload(settings.liveAsrModel)}
                  onOpenSettings={() => setPage("settings")}
                />
              )}
              searchQuery={searchQuery}
              searchHits={searchHits}
              zoomStatus={zoomStatus}
              zoomAutoFillTitle={settings.zoomAutoFillTitle}
              timetableMatch={timetableSummary?.current_match ?? null}
              onRefreshZoom={() => void refreshZoom()}
              onSearchChange={(q) => handleSearch(q)}
              onStartRecording={async (title, courseId, audioSource) => {
                setErrorMsg(null);
                try {
                  elapsedBaseMsRef.current = 0;
                  recordingSegmentStartRef.current = null;
                  setElapsedBaseMs(0);
                  setRecordingStartedAtMs(null);
                  const created = await desktopApi.startManualRecording(title, courseId, audioSource, locale);
                  setSelectedSessionId(created.session_id);
                  await refreshCore();
                } catch (err) {
                  showError(err);
                }
              }}
              onPauseRecording={() => void handlePauseRecording()}
              onResumeRecording={() => void handleResumeRecording()}
              onStopRecording={() => void handleStopRecording()}
              onImportNativeFile={async (courseId, path) => {
                setErrorMsg(null);
                try {
                  const imported = path
                    ? await desktopApi.importAudioFile(path, courseId, locale)
                    : await desktopApi.pickAndImportAudioFile(courseId, locale);
                  if (!imported) return true;
                  await refreshCore();
                  if (imported.warnings.length > 0) {
                    setNoticeMsg(
                      translate("home.importedWarn", { warnings: imported.warnings.join(" / ") })
                    );
                  } else {
                    showToast(translate("home.importedTitle", { title: imported.session.title }));
                  }
                  handleOpenSession(imported.session.session_id);
                  return true;
                } catch (err) {
                  showError(err);
                  return false;
                }
              }}
              onImportDemoFile={async (fileName, courseId) => {
                const imported = await desktopApi.importAudioDemoFile(fileName, courseId);
                await refreshCore();
                handleOpenSession(imported.session_id);
              }}
              onOpenSession={handleOpenSession}
              onOpenTimetableUrl={async (url) => {
                setErrorMsg(null);
                try {
                  await desktopApi.openTimetableUrl(url);
                } catch (err) {
                  showError(err);
                }
              }}
              onOpenLibrary={() => setPage("library")}
              onOpenJobs={() => setPage("jobs")}
              updater={updater}
              onOpenUpdateSettings={() => {
                setSettingsTabRequest((prev) => ({ tab: "about", seq: (prev?.seq ?? 0) + 1 }));
                setPage("settings");
              }}
            />
          )}

          {page === "library" && (
            <LibraryPage
              locale={locale}
              courses={courses}
              sessions={sessions}
              deletedSessions={deletedSessions}
              recordingState={recordingState}
              recordingSessionId={recordingSessionId}
              transcribingSessionIds={
                new Set([
                  ...(transcribingSessionId ? [transcribingSessionId] : []),
                  ...jobs
                    .filter((j) => j.kind === "asr" && (j.status === "queued" || j.status === "running"))
                    .map((j) => j.session_id),
                ])
              }
              onOpenSession={(id) => handleOpenSession(id)}
              onExportSession={(id) => handleOpenExport(id, "library")}
              onUpdateSessionMetadata={(id, patch) => void handleUpdateSessionMetadata(id, patch)}
              onCreateCourse={async (name, code) => {
                try {
                  await desktopApi.createCourse(name, code);
                  await refreshCore();
                  showToast(translate("home.courseCreated", { name }));
                } catch (err) {
                  showError(err);
                }
              }}
              onUpdateCourse={async (courseId, name) => {
                try {
                  await desktopApi.updateCourse(courseId, name);
                  await refreshCore();
                  showToast(translate("library.courseRenamed", { name }));
                } catch (err) {
                  showError(err);
                }
              }}
              onDeleteCourse={async (courseId) => {
                try {
                  await desktopApi.deleteCourse(courseId);
                  await refreshCore();
                  showToast(t.library.courseDeleted);
                } catch (err) {
                  showError(err);
                }
              }}
              onDeleteSession={async (id, mode) => {
                try {
                  const target =
                    sessions.find((s) => s.session_id === id) ??
                    deletedSessions.find((s) => s.session_id === id);
                  const report = await desktopApi.deleteSession(id, mode, locale);
                  await refreshCore();
                  if (report.residual_copies.length > 0) {
                    setNoticeMsg(
                      translate("library.residualCopiesNotice", {
                        notice: report.notice,
                        paths: report.residual_copies.join(", "),
                      })
                    );
                  } else {
                    const key =
                      mode === "hard" ? "library.deletedPermanentNotice" : "library.movedToTrashNotice";
                    showToast(translate(key, { title: target?.title ?? "" }));
                  }
                } catch (err) {
                  showError(err);
                }
              }}
              onRestoreSession={async (id) => {
                try {
                  const restored = await desktopApi.restoreSession(id);
                  await refreshCore();
                  showToast(translate("library.restoredNotice", { title: restored.title }));
                } catch (err) {
                  showError(err);
                }
              }}
              onEmptyTrash={async () => {
                try {
                  const count = await desktopApi.emptyTrash();
                  await refreshDeletedSessions();
                  if (count > 0) {
                    showToast(translate("library.emptyTrashNotice", { count }));
                  }
                } catch (err) {
                  showError(err);
                }
              }}
            />
          )}

          {page === "detail" && (
            <SessionDetailPage
              locale={locale}
              courses={courses}
              sessions={sessions}
              session={selectedSession}
              revisionInfos={revisionInfos}
              activeRevision={activeRevision}
              summaries={summaries}
              sessionAudio={sessionAudio}
              audioLoading={audioLoading}
              loading={detailLoading}
              transcribing={
                selectedSession !== null &&
                (transcribingSessionId === selectedSession.session_id ||
                  jobs.some(
                    (j) =>
                      j.session_id === selectedSession.session_id &&
                      j.kind === "asr" &&
                      (j.status === "queued" || j.status === "running")
                  ))
              }
              transcribeProgress={
                selectedSession !== null
                  ? (jobs.find(
                      (j) =>
                        j.session_id === selectedSession.session_id &&
                        j.kind === "asr" &&
                        (j.status === "queued" || j.status === "running")
                    )?.progress ?? null)
                  : null
              }
              generatingSummary={
                selectedSession !== null &&
                (generatingSummarySessionId === selectedSession.session_id ||
                  jobs.some(
                    (j) =>
                      j.session_id === selectedSession.session_id &&
                      j.kind === "summarize" &&
                      (j.status === "queued" || j.status === "running")
                  ))
              }
              summaryProgress={
                selectedSession !== null && generatingSummarySessionId === selectedSession.session_id
                  ? summaryProgress
                  : null
              }
              summaryDisabled={settings.summaryEngine === "none"}
              summaryIsCloud={settings.summaryEngine === "cloud"}
              summaryProvider={settings.summaryEngine === "cloud" ? settings.cloudProvider : "llamacpp"}
              summaryModelId={settings.summaryEngine === "cloud" ? settings.cloudModelId : settings.defaultLlmModel}
              initialSeekMs={seekMs}
              onBack={() => setPage("library")}
              onSelectSession={(id) => {
                setSelectedSessionId(id);
                setSeekMs(0);
              }}
              onExport={() => {
                if (selectedSession) handleOpenExport(selectedSession.session_id, "detail");
              }}
              onNotify={(msg) => showToast(msg)}
              onRenameSession={async (title) => {
                if (!selectedSession) return;
                await handleRenameSession(selectedSession.session_id, title);
              }}
              onUpdateCourse={async (courseId) => {
                if (!selectedSession) return;
                await handleUpdateSessionMetadata(selectedSession.session_id, { courseId });
              }}
              onTranscribe={async () => {
                if (!selectedSession) return;
                const targetSessionId = selectedSession.session_id;
                setTranscribingSessionId(targetSessionId);
                setErrorMsg(null);
                try {
                  const res = await desktopApi.transcribeSession(
                    targetSessionId,
                    settings.defaultAsrModel
                  );
                  await refreshCore();
                  if (selectedSessionIdRef.current === targetSessionId) {
                    await loadSessionDetail(targetSessionId, {
                      preservePlayback: true,
                      revisionId: res.revision?.revision_id,
                    });
                  }
                  if (res.job.status === "cancelled") {
                    showToast(t.detail.transcribeCancelled, "info");
                  } else if (res.job.status === "succeeded") {
                    setNoticeMsg(res.reused_existing ? t.detail.transcribeReused : t.detail.transcribeDone);
                  } else {
                    setErrorMsg(res.job.error ?? translate("detail.transcribeUnavailable"));
                  }
                } catch (err) {
                  showError(err);
                } finally {
                  setTranscribingSessionId((cur) => (cur === targetSessionId ? null : cur));
                }
              }}
              onCancelTranscribe={() => {
                if (!selectedSession) return;
                void desktopApi.cancelSessionTranscription(selectedSession.session_id);
              }}
              onSaveDerivedEdit={async (parentRevId, segId, text) => {
                if (!selectedSession) return;
                try {
                  const created = await desktopApi.saveDerivedEdit(
                    selectedSession.session_id,
                    parentRevId,
                    segId,
                    text
                  );
                  await refreshCore();
                  await loadSessionDetail(selectedSession.session_id, {
                    preservePlayback: true,
                    revisionId: created.revision_id,
                  });
                  showToast(t.detail.revisionSaved);
                } catch (err) {
                  showError(err);
                }
              }}
              onRestoreRevision={async (revId) => {
                if (!selectedSession) return;
                try {
                  await desktopApi.restoreRevision(selectedSession.session_id, revId);
                  await refreshCore();
                  await loadSessionDetail(selectedSession.session_id, {
                    preservePlayback: true,
                    revisionId: revId,
                  });
                  showToast(t.detail.revisionRestored);
                } catch (err) {
                  showError(err);
                }
              }}
              onDeleteSummary={async (summaryId) => {
                if (!selectedSession) return;
                try {
                  await desktopApi.deleteSummary(selectedSession.session_id, summaryId);
                  await loadSessionDetail(selectedSession.session_id, { preservePlayback: true });
                  showToast(t.detail.summaryDeleted);
                } catch (err) {
                  showError(err);
                }
              }}
              onCancelSummary={() => {
                if (!selectedSession) return;
                void desktopApi.cancelSessionSummary(selectedSession.session_id);
              }}
              onGenerateSummary={async (templateId, customPrompt) => {
                if (!selectedSession) return;
                const targetSessionId = selectedSession.session_id;
                setGeneratingSummarySessionId(targetSessionId);
                setSummaryProgress(null);
                setErrorMsg(null);
                try {
                  const out = await desktopApi.generateLocalSummary(
                    targetSessionId,
                    templateId,
                    customPrompt
                  );
                  if (selectedSessionIdRef.current === targetSessionId) {
                    await loadSessionDetail(targetSessionId, { preservePlayback: true });
                  }
                  if (out.fallbackReason) {
                    setNoticeMsg(translate("detail.summaryFallback", { reason: out.fallbackReason }));
                  }
                } catch (err) {
                  if (String(err).toLowerCase().includes("cancel")) {
                    showToast(t.detail.summaryCancelled, "info");
                  } else {
                    showError(err);
                  }
                } finally {
                  setGeneratingSummarySessionId((cur) => (cur === targetSessionId ? null : cur));
                }
              }}
            />
          )}

          {page === "export" && (
            <ExportPage
              locale={locale}
              sessions={sessions}
              selectedSession={selectedSession}
              revision={activeRevision}
              summaries={summaries}
              detailLoading={detailLoading}
              backLabel={exportReturnPage === "detail" ? t.export.backToSession : t.export.backToLibrary}
              onBack={() => setPage(exportReturnPage)}
              onSelectSession={(id) => setSelectedSessionId(id)}
              onNotice={(msg) => showToast(msg)}
              onError={setErrorMsg}
            />
          )}

          {page === "chat" && (
            <ChatPage
              locale={locale}
              courses={courses}
              defaultProvider={settings.summaryEngine === "cloud" ? "cloud" : "local"}
              cloudProvider={settings.cloudProvider}
              cloudModelId={settings.cloudModelId}
              localModelId={settings.defaultLlmModel}
              onOpenSession={handleOpenSession}
            />
          )}

          {page === "jobs" && (
            <JobsPage
              locale={locale}
              jobs={jobs}
              sessions={sessions}
              onRefreshJobs={refreshJobsOnly}
              onRetryJob={async (jobId) => {
                retryingJobIdsRef.current.add(jobId);
                try {
                  const retried = await desktopApi.retryJob(jobId);
                  await refreshJobsOnly();
                  void desktopApi.listSessions().then(setSessions).catch(() => {});
                  if (retried.status === "cancelled") {
                    showToast(
                      retried.kind === "asr"
                        ? t.detail.transcribeCancelled
                        : t.detail.summaryCancelled,
                      "info"
                    );
                  } else if (retried.status === "failed") {
                    setErrorMsg(retried.error ?? t.jobs.retryFailed);
                  } else {
                    showToast(t.jobs.retryStarted);
                  }
                } catch (err) {
                  showError(err);
                } finally {
                  retryingJobIdsRef.current.delete(jobId);
                }
              }}
              onCancelJob={async (job) => {
                try {
                  if (job.kind === "asr") {
                    await desktopApi.cancelSessionTranscription(job.session_id);
                  } else if (job.kind === "summarize") {
                    await desktopApi.cancelSessionSummary(job.session_id);
                  }
                } catch (err) {
                  showError(err);
                }
              }}
              onDeleteJob={async (jobId) => {
                try {
                  await desktopApi.deleteJob(jobId);
                  await refreshJobsOnly();
                } catch (err) {
                  showError(err);
                }
              }}
              onClearFinishedJobs={async () => {
                try {
                  const removed = await desktopApi.clearFinishedJobs();
                  await refreshJobsOnly();
                  if (removed > 0) {
                    showToast(translate("jobs.clearedToast", { count: removed }));
                  }
                } catch (err) {
                  showError(err);
                }
              }}
              onOpenSession={(id) => handleOpenSession(id)}
            />
          )}

          {page === "settings" && (
            <SettingsPage
              locale={locale}
              updater={updater}
              requestedTab={settingsTabRequest}
              zoomCaptureSupported={zoomStatus?.audio_capture_supported ?? false}
              showMacPermissions={precheck.is_macos}
              accessibilityRequested={permissionResults.accessibility !== undefined}
              micPermissionOk={precheck.audio_permission_ok}
              audioCapturePermissionOk={precheck.audio_capture_permission_ok}
              screenRecordingPermissionOk={precheck.screen_recording_permission_ok}
              accessibilityPermissionOk={precheck.accessibility_permission_ok}
              settings={settings}
              models={models}
              selfTestByModel={selfTestByModel}
              testingModelId={testingModelId}
              asrRuntimeDetection={asrRuntimeDetection}
              detectingAsrRuntime={detectingAsrRuntime}
              asrRuntimeDetectError={asrRuntimeDetectError}
              asrRuntimeStatus={asrRuntimeStatus}
              runningRuntimeSelfTest={runningRuntimeSelfTest}
              asrRuntimeActionError={asrRuntimeActionError}
              recommendedAsrModelId={recommendedAsrModelId}
              onDetectAsrRuntime={() => void refreshAsrRuntime()}
              onInstallAsrRuntime={(variant) => void handleInstallAsrRuntime(variant)}
              onCancelAsrRuntimeInstall={() => void handleCancelAsrRuntimeInstall()}
              onRunAsrRuntimeSelfTest={() => void handleRunAsrRuntimeSelfTest()}
              onUpdateSettings={(patch) => void persistSettings(patch)}
              onDownloadModel={handleDownloadModel}
              {...modelActions}
              onSelfTestModel={(id) => void handleSelfTestModel(id)}
              onRequestMicPermission={() => void handleRequestMicPermission()}
              onRequestAudioCapturePermission={() => void handleRequestAudioCapturePermission()}
              onRequestScreenRecordingPermission={() =>
                void handleRequestScreenRecordingPermission()
              }
              onRequestAccessibilityPermission={() =>
                void handleRequestAccessibilityPermission()
              }
              onOpenPrivacySettings={(k) => void handleOpenPrivacySettings(k)}
              onOpenOnboarding={() => setReopenedOnboarding(true)}
              timetableSummary={timetableSummary}
              onImportTimetableFile={async () => {
                setErrorMsg(null);
                try {
                  const res = await desktopApi.pickAndImportTimetable();
                  if (!res) return;
                  setTimetableSummary(res);
                  void refreshZoom();
                  showToast(translate("timetable.importedToast", { count: res.course_count }));
                } catch (err) {
                  showError(err);
                }
              }}
              onImportTimetableJson={async (json) => {
                setErrorMsg(null);
                try {
                  const res = await desktopApi.importTimetableJson(json);
                  setTimetableSummary(res);
                  void refreshZoom();
                  showToast(translate("timetable.importedToast", { count: res.course_count }));
                } catch (err) {
                  showError(err);
                }
              }}
              onClearTimetable={async () => {
                setErrorMsg(null);
                try {
                  await desktopApi.clearTimetable();
                  await refreshTimetable();
                  void refreshZoom();
                  showToast(t.timetable.clearedToast);
                } catch (err) {
                  showError(err);
                }
              }}
            />
          )}
          </div>
            </div>
          </main>
        </div>
      </div>

      <CommandPalette
        isOpen={paletteOpen}
        locale={locale}
        sessions={sessions}
        courses={courses}
        recordingSessionId={liveActive ? recordingSessionId : null}
        onClose={() => setPaletteOpen(false)}
        onNavigate={(nextPage) => setPage(nextPage)}
        onOpenSession={handleOpenSession}
      />

      <Toast toaster={toaster} />
    </SerendieProvider>
  );
};
