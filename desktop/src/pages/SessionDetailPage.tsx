import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Course,
  Segment,
  SessionMetadata,
  Summary,
  TranscriptRevision,
  formatMsShort,
} from "@lectra/schema";
import {
  Button,
  IconButton,
  TabItem,
  Tabs,
  TextArea,
  TextField,
} from "@serendie/ui";
import type { GenerationProgress, RevisionInfo, SessionAudio } from "../api/client";
import { GenerationProgressCard } from "../components/GenerationProgressCard";
import { Locale, useMessages } from "../i18n";
import { useTranslation } from "react-i18next";
import { HighlightText } from "../components/HighlightText";
import {
  ConfirmDialog,
  EmptyState,
  SerendieSelect,
  StatusBadge,
  SymIcon,
} from "../components/SerendieControls";
import { PlaybackWaveform, decodeWaveformPeaks } from "../components/PlaybackWaveform";
import { SummaryMarkdown } from "../components/SummaryMarkdown";

const PLAYBACK_RATES = [0.75, 1, 1.25, 1.5, 2] as const;

function formatPlaybackRate(rate: number): string {
  return Number.isInteger(rate) ? `${rate}.0x` : `${rate}x`;
}

const SHIMMER_ROWS = [
  { key: "s1", widthClass: "shimmer-w-lg" },
  { key: "s2", widthClass: "shimmer-w-full" },
  { key: "s3", widthClass: "shimmer-w-md" },
  { key: "s4", widthClass: "shimmer-w-full" },
  { key: "s5", widthClass: "shimmer-w-sm" },
  { key: "s6", widthClass: "shimmer-w-lg" },
  { key: "s7", widthClass: "shimmer-w-md" },
] as const;

function findActiveSegmentId(segments: Segment[], playMs: number): string | null {
  // Binary search on time-ordered segments to avoid O(N) scan on every timeupdate tick.
  let lo = 0;
  let hi = segments.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    const seg = segments[mid];
    if (playMs < seg.start_ms) {
      hi = mid - 1;
    } else if (playMs >= seg.end_ms) {
      lo = mid + 1;
    } else {
      return seg.segment_id;
    }
  }
  return null;
}

function resolveSpeakerLabel(
  speakerId: string | null,
  speakerKind: string,
  selfLabel: string
): string | null {
  if (speakerId && speakerId.trim() && speakerId.toLowerCase() !== "unknown") {
    return speakerId.trim();
  }
  if (speakerKind === "self") return selfLabel;
  return null;
}

interface TranscriptRowProps {
  seg: Segment;
  active: boolean;
  isEditing: boolean;
  draftText: string;
  query: string;
  speakerHeader: string | null;
  jumpLabel: string;
  editedBadge: string;
  verbatimLabel: string;
  saveHint: string;
  cancelLabel: string;
  saveLabel: string;
  copyLabel: string;
  editLabel: string;
  activeRef: React.MutableRefObject<HTMLElement | null>;
  onSeek: (ms: number) => void;
  onCopy: (text: string) => void;
  onStartEdit: (segmentId: string, rawText: string) => void;
  onDraftChange: (text: string) => void;
  onSaveEdit: (segmentId: string, text: string) => void;
  onCancelEdit: () => void;
}

const TranscriptRow = React.memo<TranscriptRowProps>(
  ({
    seg,
    active,
    isEditing,
    draftText,
    query,
    speakerHeader,
    jumpLabel,
    editedBadge,
    verbatimLabel,
    saveHint,
    cancelLabel,
    saveLabel,
    copyLabel,
    editLabel,
    activeRef,
    onSeek,
    onCopy,
    onStartEdit,
    onDraftChange,
    onSaveEdit,
    onCancelEdit,
  }) => {
    const rawText = seg.edited ?? seg.verbatim;
    const displayText = rawText.trim();

    return (
      <div
        ref={
          active
            ? (el) => {
                activeRef.current = el;
              }
            : undefined
        }
        className={`transcript-row${active ? " highlighted" : ""}${isEditing ? " is-editing" : ""}`}
      >
        <button
          type="button"
          className="ts-chip ts-chip-compact mono tabular-nums"
          onClick={() => onSeek(seg.start_ms)}
          title={jumpLabel}
        >
          {formatMsShort(seg.start_ms)}
        </button>

        <div className="transcript-row-body">
          {speakerHeader && <div className="transcript-speaker-tag">{speakerHeader}</div>}

          {isEditing ? (
            <div className="stack-xs panel-transition">
              <TextArea
                fullWidth
                autoAdjustHeight
                rows={2}
                value={draftText}
                onChange={(e) => onDraftChange(e.target.value)}
                onKeyDown={(e) => {
                  if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                    e.preventDefault();
                    onSaveEdit(seg.segment_id, draftText);
                  } else if (e.key === "Escape") {
                    e.preventDefault();
                    onCancelEdit();
                  }
                }}
              />
              <div className="row-between">
                <span className="muted">{saveHint}</span>
                <div className="row">
                  <Button styleType="outlined" size="small" onClick={onCancelEdit}>
                    {cancelLabel}
                  </Button>
                  <Button
                    styleType="filled"
                    size="small"
                    onClick={() => onSaveEdit(seg.segment_id, draftText)}
                  >
                    {saveLabel}
                  </Button>
                </div>
              </div>
            </div>
          ) : (
            <>
              <div className="transcript-text">
                <HighlightText text={displayText} query={query} />
                {seg.edited && (
                  <StatusBadge
                    tone="primary"
                    size="small"
                    className="transcript-edited-badge"
                  >
                    {editedBadge}
                  </StatusBadge>
                )}
              </div>
              {seg.edited && seg.edited !== seg.verbatim && (
                <div className="transcript-verbatim muted">
                  {verbatimLabel}
                  {seg.verbatim.trim()}
                </div>
              )}
            </>
          )}
        </div>

        {!isEditing && (
          <div className="transcript-row-actions">
            <button
              type="button"
              className="transcript-action-btn"
              onClick={() => onCopy(displayText)}
              title={copyLabel}
              aria-label={copyLabel}
            >
              <SymIcon name="copy" size="xs" />
            </button>
            <button
              type="button"
              className="transcript-action-btn"
              onClick={() => onStartEdit(seg.segment_id, rawText)}
              title={editLabel}
              aria-label={editLabel}
            >
              <SymIcon name="edit" size="xs" />
            </button>
          </div>
        )}
      </div>
    );
  }
);

interface TranscriptTimelineProps {
  segments: Segment[];
  activeSegmentId: string | null;
  editingSegId: string | null;
  draftText: string;
  query: string;
  selfSpeakerLabel: string;
  jumpLabel: string;
  editedBadge: string;
  verbatimLabel: string;
  saveHint: string;
  cancelLabel: string;
  saveLabel: string;
  copyLabel: string;
  editLabel: string;
  activeRef: React.MutableRefObject<HTMLElement | null>;
  onSeek: (ms: number) => void;
  onCopy: (text: string) => void;
  onStartEdit: (segmentId: string, rawText: string) => void;
  onDraftChange: (text: string) => void;
  onSaveEdit: (segmentId: string, text: string) => void;
  onCancelEdit: () => void;
}

const TranscriptTimeline = React.memo<TranscriptTimelineProps>(
  ({
    segments,
    activeSegmentId,
    editingSegId,
    draftText,
    query,
    selfSpeakerLabel,
    jumpLabel,
    editedBadge,
    verbatimLabel,
    saveHint,
    cancelLabel,
    saveLabel,
    copyLabel,
    editLabel,
    activeRef,
    onSeek,
    onCopy,
    onStartEdit,
    onDraftChange,
    onSaveEdit,
    onCancelEdit,
  }) => (
    <div className="transcript-list">
      {segments.map((seg, idx) => {
        const speakerLabel = resolveSpeakerLabel(seg.speaker_id, seg.speaker_kind, selfSpeakerLabel);
        const prevSeg = idx > 0 ? segments[idx - 1] : null;
        const prevSpeaker = prevSeg
          ? resolveSpeakerLabel(prevSeg.speaker_id, prevSeg.speaker_kind, selfSpeakerLabel)
          : null;
        const speakerHeader = speakerLabel && speakerLabel !== prevSpeaker ? speakerLabel : null;
        const isEditing = editingSegId === seg.segment_id;

        return (
          <TranscriptRow
            key={seg.segment_id}
            seg={seg}
            active={seg.segment_id === activeSegmentId}
            isEditing={isEditing}
            draftText={isEditing ? draftText : ""}
            query={query}
            speakerHeader={speakerHeader}
            jumpLabel={jumpLabel}
            editedBadge={editedBadge}
            verbatimLabel={verbatimLabel}
            saveHint={saveHint}
            cancelLabel={cancelLabel}
            saveLabel={saveLabel}
            copyLabel={copyLabel}
            editLabel={editLabel}
            activeRef={activeRef}
            onSeek={onSeek}
            onCopy={onCopy}
            onStartEdit={onStartEdit}
            onDraftChange={onDraftChange}
            onSaveEdit={onSaveEdit}
            onCancelEdit={onCancelEdit}
          />
        );
      })}
    </div>
  )
);

interface TranscriptDocumentProps {
  segments: Segment[];
  activeSegmentId: string | null;
  query: string;
  jumpLabel: string;
  activeRef: React.MutableRefObject<HTMLElement | null>;
  onSeek: (ms: number) => void;
}

const TranscriptDocument = React.memo<TranscriptDocumentProps>(
  ({ segments, activeSegmentId, query, jumpLabel, activeRef, onSeek }) => (
    <div className="transcript-document">
      {segments.map((seg) => {
        const active = seg.segment_id === activeSegmentId;
        const text = (seg.edited ?? seg.verbatim).trim();
        if (!text) return null;
        return (
          <span
            key={seg.segment_id}
            ref={
              active
                ? (el) => {
                    activeRef.current = el;
                  }
                : undefined
            }
            role="button"
            tabIndex={0}
            className={`doc-segment${active ? " active" : ""}`}
            onClick={() => onSeek(seg.start_ms)}
            onKeyDown={(e) => {
              if (e.key === "Enter" || e.key === " ") {
                e.preventDefault();
                onSeek(seg.start_ms);
              }
            }}
            title={`${formatMsShort(seg.start_ms)} · ${jumpLabel}`}
          >
            <HighlightText text={text} query={query} />{" "}
          </span>
        );
      })}
    </div>
  )
);

interface SessionDetailPageProps {
  locale: Locale;
  courses: Course[];
  sessions: SessionMetadata[];
  session: SessionMetadata | null;
  revisionInfos: RevisionInfo[];
  activeRevision: TranscriptRevision | null;
  summaries: Summary[];
  sessionAudio: SessionAudio | null;
  loading: boolean;
  /** Audio is still being prepared (transcript and summaries are already shown). */
  audioLoading: boolean;
  transcribing: boolean;
  transcribeProgress?: number | null;
  generatingSummary: boolean;
  summaryProgress: GenerationProgress | null;
  summaryDisabled?: boolean;
  summaryIsCloud?: boolean;
  summaryProvider?: string;
  summaryModelId?: string;
  initialSeekMs?: number;
  onBack: () => void;
  onSelectSession: (sessionId: string) => void;
  onExport: () => void;
  onRenameSession: (title: string) => void;
  onUpdateCourse: (courseId: string | null) => void;
  onTranscribe: () => void;
  onCancelTranscribe: () => void;
  onSaveDerivedEdit: (parentRevId: string, segmentId: string, text: string) => void;
  onRestoreRevision: (revisionId: string) => void;
  onGenerateSummary: (templateId: string, customPrompt?: string) => void;
  onCancelSummary: () => void;
  onDeleteSummary: (summaryId: string) => void;
  onNotify: (msg: string) => void;
}

function isEditableElement(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable
  );
}

export const SessionDetailPage: React.FC<SessionDetailPageProps> = ({
  locale,
  courses,
  sessions,
  session,
  revisionInfos,
  activeRevision,
  summaries,
  sessionAudio,
  loading,
  audioLoading,
  transcribing,
  transcribeProgress = null,
  generatingSummary,
  summaryProgress,
  summaryDisabled = false,
  summaryIsCloud = false,
  summaryProvider,
  summaryModelId,
  initialSeekMs = 0,
  onBack,
  onSelectSession,
  onExport,
  onRenameSession,
  onUpdateCourse,
  onTranscribe,
  onCancelTranscribe,
  onSaveDerivedEdit,
  onRestoreRevision,
  onGenerateSummary,
  onCancelSummary,
  onDeleteSummary,
  onNotify,
}) => {
  const t = useMessages();
  const { t: translate } = useTranslation();
  const audioRef = useRef<HTMLAudioElement | null>(null);
  const activeSegRef = useRef<HTMLElement | null>(null);
  const [tab, setTab] = useState<"transcript" | "summary">("transcript");
  const [playMs, setPlayMs] = useState<number>(initialSeekMs);
  const [audioDurationMs, setAudioDurationMs] = useState<number>(0);
  const [playing, setPlaying] = useState(false);
  const [playbackRate, setPlaybackRate] = useState<number>(1);
  const [editingSegId, setEditingSegId] = useState<string | null>(null);
  const [draftText, setDraftText] = useState("");
  const [templateId, setTemplateId] = useState("講義要約");
  const [customPrompt, setCustomPrompt] = useState("");
  const [pendingSummaryDelete, setPendingSummaryDelete] = useState<Summary | null>(null);
  const [expandedEvidence, setExpandedEvidence] = useState<string | null>(null);
  const [renaming, setRenaming] = useState(false);
  const [renameDraft, setRenameDraft] = useState("");
  const [transcriptQuery, setTranscriptQuery] = useState("");
  const [transcriptView, setTranscriptView] = useState<"timeline" | "document">("timeline");
  const [autoScroll, setAutoScroll] = useState(true);
  const [decodedWaveform, setDecodedWaveform] = useState<{
    audio: SessionAudio;
    peaks: number[] | null;
  } | null>(null);

  const audioDataUrl = sessionAudio?.src;
  const decodeResult = decodedWaveform?.audio === sessionAudio ? decodedWaveform : null;
  const waveformPeaks = sessionAudio?.waveformPeaks ?? decodeResult?.peaks;

  const summaryTemplates = useMemo(
    () => [
      { value: "講義要約", label: t.detail.summaryTemplates.lecture },
      { value: "重要語句", label: t.detail.summaryTemplates.keywords },
      { value: "課題・試験情報", label: t.detail.summaryTemplates.assignments },
      { value: "復習問題", label: t.detail.summaryTemplates.review },
      { value: "custom", label: t.detail.summaryTemplates.custom },
    ],
    [t.detail.summaryTemplates]
  );

  const sessionOptions = useMemo(
    () => sessions.map((s) => ({ value: s.session_id, label: s.title })),
    [sessions]
  );

  const resolveTemplateLabel = (id: string) =>
    summaryTemplates.find((tpl) => tpl.value === id)?.label ?? id;

  useEffect(() => {
    setPlayMs(initialSeekMs);
    setPlaying(false);
    setRenaming(false);
    setEditingSegId(null);
    setTranscriptQuery("");
    if (audioRef.current) {
      audioRef.current.pause();
      audioRef.current.currentTime = initialSeekMs / 1000;
      audioRef.current.playbackRate = playbackRate;
    }
  }, [session?.session_id, initialSeekMs]);

  useEffect(() => {
    if (audioRef.current) {
      audioRef.current.playbackRate = playbackRate;
    }
  }, [playbackRate, audioDataUrl]);

  useEffect(() => {
    setDecodedWaveform(null);
    if (!sessionAudio || sessionAudio.waveformPeaks !== null) return;
    let cancelled = false;
    void decodeWaveformPeaks(sessionAudio.src).then(
      (peaks) => {
        if (!cancelled) setDecodedWaveform({ audio: sessionAudio, peaks });
      },
      () => {
        if (!cancelled) setDecodedWaveform({ audio: sessionAudio, peaks: null });
      }
    );
    return () => {
      cancelled = true;
    };
  }, [sessionAudio]);

  const courseOptions = useMemo(
    () => [
      { value: "", label: t.detail.unassignedCourse },
      ...courses.map((c) => ({
        value: c.course_id,
        label: c.code ? `${c.code} · ${c.name}` : c.name,
      })),
    ],
    [courses, t.detail.unassignedCourse]
  );

  const originalRevision = useMemo(
    () => revisionInfos.find((r) => r.parent_revision_id === null) ?? revisionInfos[0] ?? null,
    [revisionInfos]
  );

  const revTimeFormatter = useMemo(
    () =>
      new Intl.DateTimeFormat(locale, {
        month: "numeric",
        day: "numeric",
        hour: "2-digit",
        minute: "2-digit",
        hourCycle: "h23",
      }),
    [locale]
  );

  const revisionOptions = useMemo(
    () =>
      revisionInfos.map((r, idx) => {
        const num = String(idx + 1);
        const originLabel =
          r.parent_revision_id === null || r.origin === "asr"
            ? t.detail.revOriginOriginal
            : r.origin === "manual"
              ? translate("detail.revOriginManual", { num })
              : r.origin === "clean"
                ? translate("detail.revOriginClean", { num })
                : translate("detail.revOriginServer", { num });
        const parsed = new Date(r.created_at);
        const localTime = Number.isNaN(parsed.getTime()) ? "" : revTimeFormatter.format(parsed);
        return {
          value: r.revision_id,
          label: localTime ? `${originLabel} (${localTime})` : originLabel,
        };
      }),
    [revisionInfos, revTimeFormatter, t.detail, translate]
  );

  const totalMs = audioDurationMs || Math.max(session?.duration_ms ?? 0, 1);
  const positionMs = Math.min(playMs, totalMs);
  const durationLabel = formatMsShort(totalMs);
  const positionLabel = formatMsShort(positionMs).padStart(durationLabel.length, "00:");

  const togglePlay = useCallback(() => {
    const el = audioRef.current;
    if (!el || !audioDataUrl) {
      setPlaying((p) => !p);
      return;
    }
    if (el.paused) {
      el.playbackRate = playbackRate;
      void el
        .play()
        .then(() => setPlaying(true))
        .catch(() => setPlaying(false));
    } else {
      el.pause();
      setPlaying(false);
    }
  }, [audioDataUrl, playbackRate]);

  const seekTo = useCallback(
    (ms: number, autoplay = true) => {
      const clamped = Math.max(0, Math.min(totalMs, ms));
      setPlayMs(clamped);
      const el = audioRef.current;
      if (el && audioDataUrl) {
        el.currentTime = clamped / 1000;
        el.playbackRate = playbackRate;
        if (!autoplay) return;
        void el
          .play()
          .then(() => setPlaying(true))
          .catch(() => {});
      }
    },
    [audioDataUrl, playbackRate, totalMs]
  );

  const skipBy = useCallback(
    (deltaMs: number) => {
      seekTo(positionMs + deltaMs, playing);
    },
    [playing, positionMs, seekTo]
  );

  const cyclePlaybackRate = () => {
    const idx = PLAYBACK_RATES.indexOf(playbackRate as (typeof PLAYBACK_RATES)[number]);
    const next = PLAYBACK_RATES[(idx + 1) % PLAYBACK_RATES.length];
    setPlaybackRate(next);
  };

  // Keyboard shortcuts for audio playback (Space: play/pause, Left/Right: -/+5s)
  useEffect(() => {
    if (!session || !audioDataUrl) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey || isEditableElement(e.target)) return;
      if (e.key === " ") {
        e.preventDefault();
        togglePlay();
      } else if (e.key === "ArrowLeft") {
        e.preventDefault();
        skipBy(-5000);
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        skipBy(5000);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [audioDataUrl, session, skipBy, togglePlay]);

  const activeSegmentId = useMemo(() => {
    if (!activeRevision) return null;
    return findActiveSegmentId(activeRevision.segments, playMs);
  }, [activeRevision, playMs]);

  // Smoothly keep the actively spoken segment in view while playing
  useEffect(() => {
    if (!autoScroll || !playing || !activeSegmentId || tab !== "transcript") return;
    activeSegRef.current?.scrollIntoView({ behavior: "smooth", block: "nearest" });
  }, [activeSegmentId, autoScroll, playing, tab]);

  const filteredSegments = useMemo(() => {
    const segs = activeRevision?.segments ?? [];
    const q = transcriptQuery.trim().toLowerCase();
    if (!q) return segs;
    return segs.filter((seg) => {
      const text = (seg.edited ?? seg.verbatim).toLowerCase();
      return text.includes(q) || seg.verbatim.toLowerCase().includes(q);
    });
  }, [activeRevision, transcriptQuery]);

  const copyText = useCallback(
    async (value: string) => {
      try {
        await navigator.clipboard.writeText(value);
        onNotify(t.common.copied);
      } catch {
        // Ignore clipboard rejection in restricted contexts
      }
    },
    [onNotify, t.common.copied]
  );

  const handleCopySegment = useCallback(
    (value: string) => {
      void copyText(value);
    },
    [copyText]
  );

  const handleStartEdit = useCallback((segmentId: string, rawText: string) => {
    setEditingSegId(segmentId);
    setDraftText(rawText);
  }, []);

  const handleCancelEdit = useCallback(() => {
    setEditingSegId(null);
  }, []);

  const activeRevisionId = activeRevision?.revision_id ?? null;
  const handleSaveEdit = useCallback(
    (segmentId: string, text: string) => {
      if (!activeRevisionId) return;
      onSaveDerivedEdit(activeRevisionId, segmentId, text);
      setEditingSegId(null);
    },
    [activeRevisionId, onSaveDerivedEdit]
  );

  const handleSeekSegment = useCallback(
    (ms: number) => {
      seekTo(ms);
    },
    [seekTo]
  );

  const handleWaveformSeek = useCallback(
    (ms: number, autoplay = false) => {
      seekTo(ms, autoplay);
    },
    [seekTo]
  );

  if (!session) {
    return (
      <div className="stack">
        <div className="row">
          <Button
            styleType="ghost"
            size="small"
            leftIcon={<SymIcon name="arrow-left" size="xs" />}
            onClick={onBack}
          >
            {t.detail.backToLibrary}
          </Button>
        </div>
        <section className="card">
          <EmptyState
            icon="audio-lines"
            title={t.detail.selectPrompt}
            description={t.detail.selectPromptDesc}
            action={
              <Button styleType="outlined" size="small" onClick={onBack}>
                {t.detail.backToLibrary}
              </Button>
            }
          />
        </section>
      </div>
    );
  }

  const commitRename = () => {
    const trimmed = renameDraft.trim();
    if (trimmed && trimmed !== session.title) {
      onRenameSession(trimmed);
    }
    setRenaming(false);
  };

  const canGenerateSummary =
    Boolean(activeRevision) &&
    !generatingSummary &&
    (templateId !== "custom" || customPrompt.trim().length > 0);

  return (
    <div className="stack">
      <audio
        ref={audioRef}
        src={audioDataUrl}
        onTimeUpdate={(e) => setPlayMs(Math.round(e.currentTarget.currentTime * 1000))}
        onEmptied={() => {
          setAudioDurationMs(0);
          setPlaying(false);
        }}
        onLoadedMetadata={(e) => {
          e.currentTarget.playbackRate = playbackRate;
          if (Number.isFinite(e.currentTarget.duration)) {
            setAudioDurationMs(Math.round(e.currentTarget.duration * 1000));
            if (initialSeekMs > 0 && e.currentTarget.currentTime === 0) {
              e.currentTarget.currentTime = Math.min(
                initialSeekMs / 1000,
                e.currentTarget.duration
              );
            }
          }
        }}
        onEnded={() => setPlaying(false)}
      />

      {/* Top Navigation, Session Switcher & Export Bar */}
      <div className="row-between">
        <div className="row">
          <Button
            styleType="ghost"
            size="small"
            leftIcon={<SymIcon name="arrow-left" size="xs" />}
            onClick={onBack}
          >
            {t.detail.backToLibrary}
          </Button>
          {sessions.length > 1 && (
            <SerendieSelect
              className="sd-select-md"
              items={sessionOptions}
              value={session.session_id}
              onChange={onSelectSession}
              ariaLabel={t.detail.switchSession}
            />
          )}
        </div>
        <Button
          styleType="outlined"
          size="small"
          leftIcon={<SymIcon name="download" size="xs" />}
          onClick={onExport}
        >
          {t.detail.exportSession}
        </Button>
      </div>

      {/* Session Header Card */}
      <section className="card stack-sm">
        <div className="row-between row-start">
          <div className="stack-xs session-header-main">
            {renaming ? (
              <form
                className="row rename-inline-form panel-transition"
                onSubmit={(e) => {
                  e.preventDefault();
                  commitRename();
                }}
              >
                <div className="sd-field-flex">
                  <TextField
                    fullWidth
                    autoFocus
                    value={renameDraft}
                    onChange={(e) => setRenameDraft(e.target.value)}
                    placeholder={t.detail.renamePlaceholder}
                    aria-label={t.detail.renamePlaceholder}
                    onKeyDown={(e) => {
                      if (e.key === "Escape") setRenaming(false);
                    }}
                  />
                </div>
                <Button
                  type="submit"
                  styleType="filled"
                  size="small"
                  disabled={!renameDraft.trim()}
                >
                  {t.detail.saveRevision}
                </Button>
                <Button
                  type="button"
                  styleType="outlined"
                  size="small"
                  onClick={() => setRenaming(false)}
                >
                  {t.detail.cancel}
                </Button>
              </form>
            ) : (
              <div className="row">
                <h2 className="page-heading">{session.title}</h2>
                <IconButton
                  shape="rectangle"
                  styleType="ghost"
                  size="small"
                  className="sd-icon-btn-compact"
                  icon={<SymIcon name="edit" size="xs" />}
                  onClick={() => {
                    setRenameDraft(session.title);
                    setRenaming(true);
                  }}
                  title={t.detail.renameSession}
                  aria-label={t.detail.renameSession}
                />
              </div>
            )}
            <div className="row muted mono tabular-nums">
              <span>
                {new Date(session.started_at).toLocaleString(locale === "ja" ? "ja-JP" : "en-US")}
              </span>
              {loading ? (
                <span className="shimmer-box shimmer-pill" aria-hidden="true" />
              ) : (
                <span>· {activeRevision?.model_id ?? t.detail.notTranscribed}</span>
              )}
            </div>
          </div>

          <div className="row">
            <SerendieSelect
              size="small"
              className="sd-select-sm"
              items={courseOptions}
              value={session.course_id ?? ""}
              onChange={(val) => onUpdateCourse(val || null)}
              ariaLabel={t.detail.courseLabel}
            />
            <Button
              styleType="filled"
              size="small"
              isLoading={transcribing}
              disabled={transcribing || loading}
              leftIcon={<SymIcon name="captions" size="xs" />}
              onClick={onTranscribe}
            >
              {transcribing
                ? transcribeProgress && transcribeProgress > 0
                  ? `${t.detail.transcribing} ${Math.min(100, Math.round(transcribeProgress * 100))}%`
                  : t.detail.transcribing
                : t.detail.transcribe}
            </Button>
            {transcribing && (
              <Button
                styleType="outlined"
                size="small"
                leftIcon={<SymIcon name="stop" size="xs" />}
                onClick={onCancelTranscribe}
              >
                {t.detail.cancel}
              </Button>
            )}
            {!loading && activeRevision && (
              <StatusBadge tone="primary" size="small">
                {activeRevision.origin === "manual"
                  ? t.detail.editedBadge
                  : t.detail.originalBadge}
              </StatusBadge>
            )}
            {!loading &&
              originalRevision &&
              activeRevision &&
              originalRevision.revision_id !== activeRevision.revision_id && (
                <Button
                  styleType="outlined"
                  size="small"
                  leftIcon={<SymIcon name="refresh" size="xs" />}
                  onClick={() => onRestoreRevision(originalRevision.revision_id)}
                >
                  {t.detail.restoreOriginal}
                </Button>
              )}
          </div>
        </div>
      </section>

      {/* Sticky Compact Audio Player & Dense Waveform */}
      <section className="card sticky-player-card" aria-label={t.detail.audioTimeline}>
        <div className="sticky-player-row">
          <div className="player-transport-group">
            <IconButton
              shape="rectangle"
              styleType="ghost"
              size="small"
              className="sd-icon-btn-compact"
              onClick={() => skipBy(-10_000)}
              disabled={!audioDataUrl}
              title={t.detail.skipBack10}
              aria-label={t.detail.skipBack10}
              icon={<SymIcon name="rotate-ccw" size="xs" />}
            />
            <IconButton
              shape="rectangle"
              styleType="filled"
              size="small"
              className="sd-play-btn"
              onClick={togglePlay}
              disabled={!audioDataUrl}
              title={audioDataUrl ? (playing ? t.detail.pause : t.detail.play) : t.detail.noAudio}
              aria-label={playing ? t.detail.pause : t.detail.play}
              icon={<SymIcon name={playing ? "pause" : "play"} size="xs" />}
            />
            <IconButton
              shape="rectangle"
              styleType="ghost"
              size="small"
              className="sd-icon-btn-compact"
              onClick={() => skipBy(10_000)}
              disabled={!audioDataUrl}
              title={t.detail.skipForward10}
              aria-label={t.detail.skipForward10}
              icon={<SymIcon name="rotate-cw" size="xs" />}
            />
          </div>

          <span className="sticky-player-time mono tabular-nums text-strong">
            {positionLabel} / {durationLabel}
          </span>

          {(loading || audioLoading) && !audioDataUrl ? (
            <div className="shimmer-box shimmer-waveform" aria-hidden="true" />
          ) : (
            <PlaybackWaveform
              locale={locale}
              peaks={waveformPeaks}
              durationMs={totalMs}
              positionMs={positionMs}
              audioRef={audioRef}
              playing={playing}
              disabled={!audioDataUrl}
              ariaLabel={t.detail.audioTimeline}
              onSeek={handleWaveformSeek}
            />
          )}

          <span className="player-divider" aria-hidden="true" />

          <button
            type="button"
            className="waveform-zoom-pill mono tabular-nums"
            disabled={!audioDataUrl}
            onClick={cyclePlaybackRate}
            title={t.detail.playbackRate}
            aria-label={`${t.detail.playbackRate}: ${formatPlaybackRate(playbackRate)}`}
          >
            {formatPlaybackRate(playbackRate)}
          </button>
        </div>
        {!loading && !audioLoading && !audioDataUrl && (
          <div className="muted sticky-player-note">{t.detail.noAudio}</div>
        )}
        {sessionAudio && sessionAudio.damagedChunks > 0 && (
          <div className="muted sticky-player-note" role="status">
            {translate("detail.damagedAudio", { count: sessionAudio.damagedChunks })}
          </div>
        )}
        {decodeResult?.peaks === null && (
          <div className="muted sticky-player-note">{t.detail.waveformUnavailable}</div>
        )}
      </section>

      {/* Tabs + Revision Selector */}
      <div className="row-between">
        <Tabs
          value={tab}
          className="sd-tabs-bar sd-tabs-inline"
          onValueChange={(details) => {
            if (details.value === "transcript" || details.value === "summary") {
              setTab(details.value);
            }
          }}
        >
          <TabItem title={t.detail.transcriptTab} value="transcript" />
          <TabItem
            title={t.detail.summaryTab}
            value="summary"
            badge={summaries.length > 0 ? summaries.length : undefined}
          />
        </Tabs>

        {revisionInfos.length > 1 && tab === "transcript" && (
          <SerendieSelect
            className="sd-select-lg"
            items={revisionOptions}
            value={activeRevision?.revision_id ?? ""}
            onChange={onRestoreRevision}
            ariaLabel="Revision selector"
          />
        )}
      </div>

      {loading && (
        <section className="card stack-sm" aria-busy="true" aria-label={t.common.loading}>
          <div className="shimmer-toolbar-row" aria-hidden="true">
            <div className="shimmer-box shimmer-search" />
            <div className="shimmer-box shimmer-btn" />
            <div className="shimmer-box shimmer-btn" />
          </div>
          <div className="transcript-list" aria-hidden="true">
            {SHIMMER_ROWS.map((row) => (
              <div key={row.key} className="shimmer-transcript-row">
                <div className="shimmer-box shimmer-ts" />
                <div className={`shimmer-box shimmer-line ${row.widthClass}`} />
              </div>
            ))}
          </div>
        </section>
      )}

      {/* Transcript Tab */}
      {!loading && tab === "transcript" && (
        <section key="transcript" className="card stack-sm panel-transition">
          {!activeRevision || activeRevision.segments.length === 0 ? (
            <EmptyState
              icon="captions"
              title={t.detail.noTranscriptTitle}
              description={t.detail.noTranscriptDesc}
              action={
                <Button
                  styleType="filled"
                  size="small"
                  isLoading={transcribing}
                  disabled={transcribing}
                  leftIcon={<SymIcon name="captions" size="xs" />}
                  onClick={onTranscribe}
                >
                  {transcribing
                    ? transcribeProgress && transcribeProgress > 0
                      ? `${t.detail.transcribing} ${Math.min(100, Math.round(transcribeProgress * 100))}%`
                      : t.detail.transcribing
                    : t.detail.transcribe}
                </Button>
              }
            />
          ) : (
            <>
              {/* Compact Transcript Toolbar */}
              <div className="transcript-toolbar">
                <div className="transcript-search-box">
                  <TextField
                    fullWidth
                    value={transcriptQuery}
                    onChange={(e) => setTranscriptQuery(e.target.value)}
                    placeholder={t.detail.searchInSession}
                    aria-label={t.detail.searchInSession}
                    leftContent={
                      <SymIcon name="magnifying-glass" size="xs" className="sd-icon-muted" />
                    }
                  />
                  {transcriptQuery && (
                    <div className="row transcript-search-meta">
                      <StatusBadge tone="notice" size="small" tabular>
                        {translate("detail.matchCount", { count: filteredSegments.length })}
                      </StatusBadge>
                      <IconButton
                        shape="rectangle"
                        styleType="ghost"
                        size="small"
                        icon={<SymIcon name="close" size="xs" />}
                        onClick={() => setTranscriptQuery("")}
                        aria-label={t.common.clear}
                      />
                    </div>
                  )}
                </div>

                <div className="row transcript-toolbar-actions">
                  <div className="segmented-control" role="group" aria-label={t.detail.transcriptTab}>
                    <button
                      type="button"
                      className={`segmented-btn${transcriptView === "timeline" ? " active" : ""}`}
                      onClick={() => setTranscriptView("timeline")}
                      aria-pressed={transcriptView === "timeline"}
                    >
                      <SymIcon name="list" size="xs" />
                      <span>{t.detail.viewTimeline}</span>
                    </button>
                    <button
                      type="button"
                      className={`segmented-btn${transcriptView === "document" ? " active" : ""}`}
                      onClick={() => setTranscriptView("document")}
                      aria-pressed={transcriptView === "document"}
                    >
                      <SymIcon name="align-left" size="xs" />
                      <span>{t.detail.viewDocument}</span>
                    </button>
                  </div>

                  <button
                    type="button"
                    className={`toggle-chip${autoScroll ? " active" : ""}`}
                    onClick={() => setAutoScroll((prev) => !prev)}
                    aria-pressed={autoScroll}
                  >
                    <SymIcon name="play-circle" size="xs" />
                    <span>{t.detail.autoScroll}</span>
                  </button>

                  <Button
                    styleType="outlined"
                    size="small"
                    leftIcon={<SymIcon name="copy" size="xs" />}
                    onClick={() => {
                      const fullText = activeRevision.segments
                        .map((seg) => (seg.edited ?? seg.verbatim).trim())
                        .filter(Boolean)
                        .join("\n");
                      void copyText(fullText);
                    }}
                  >
                    {t.detail.copyAll}
                  </Button>
                </div>
              </div>

              {filteredSegments.length === 0 ? (
                <div className="empty-state">{t.home.noHits}</div>
              ) : transcriptView === "document" ? (
                /* Continuous Readable Document Mode */
                <TranscriptDocument
                  segments={filteredSegments}
                  activeSegmentId={activeSegmentId}
                  query={transcriptQuery}
                  jumpLabel={t.detail.jumpToSegment}
                  activeRef={activeSegRef}
                  onSeek={handleSeekSegment}
                />
              ) : (
                /* Compact High-Density Timeline Mode */
                <TranscriptTimeline
                  segments={filteredSegments}
                  activeSegmentId={activeSegmentId}
                  editingSegId={editingSegId}
                  draftText={draftText}
                  query={transcriptQuery}
                  selfSpeakerLabel={t.detail.speakerSelf}
                  jumpLabel={t.detail.jumpToSegment}
                  editedBadge={t.detail.editedBadge}
                  verbatimLabel={t.detail.verbatimLabel}
                  saveHint={t.detail.saveHint}
                  cancelLabel={t.detail.cancel}
                  saveLabel={t.detail.saveRevision}
                  copyLabel={t.detail.copySegment}
                  editLabel={t.detail.editSegment}
                  activeRef={activeSegRef}
                  onSeek={handleSeekSegment}
                  onCopy={handleCopySegment}
                  onStartEdit={handleStartEdit}
                  onDraftChange={setDraftText}
                  onSaveEdit={handleSaveEdit}
                  onCancelEdit={handleCancelEdit}
                />
              )}
            </>
          )}
        </section>
      )}

      {/* Summary Tab */}
      {!loading && tab === "summary" && (
        <section key="summary" className="card stack panel-transition">
          {summaryDisabled ? <p className="muted">{t.summaryEngine.disabledHint}</p> : (
            <div className="summary-controls-grid">
              <SerendieSelect
                size="medium"
                items={summaryTemplates}
                value={templateId}
                onChange={setTemplateId}
                ariaLabel="Summary template"
              />
              <Button
                styleType="filled"
                size="medium"
                isLoading={generatingSummary}
                disabled={!canGenerateSummary}
                leftIcon={<SymIcon name="star" size="sm" />}
                onClick={() =>
                  onGenerateSummary(
                    templateId,
                    templateId === "custom" ? customPrompt.trim() : undefined
                  )
                }
              >
                {generatingSummary ? t.detail.generatingSummary : t.detail.generateSummary}
              </Button>
            </div>
          )}
          {!summaryDisabled && templateId === "custom" && (
            <div className="stack-xs panel-transition">
              <label htmlFor="custom-summary-prompt" className="sd-field-label">
                {t.detail.customPromptLabel}
              </label>
              <TextArea
                id="custom-summary-prompt"
                fullWidth
                autoAdjustHeight
                rows={3}
                value={customPrompt}
                onChange={(e) => setCustomPrompt(e.target.value)}
                placeholder={t.detail.customPromptPlaceholder}
              />
            </div>
          )}

          {generatingSummary && (
            <GenerationProgressCard
              locale={locale}
              progress={summaryProgress}
              isCloud={summaryIsCloud}
              providerName={summaryProvider}
              modelId={summaryModelId}
              onCancel={onCancelSummary}
              cancelLabel={t.detail.stopGeneration}
            />
          )}

          {summaries.length === 0 ? (
            generatingSummary ? null : (
            <EmptyState
              icon="sparkles"
              title={t.detail.noSummaryTitle}
              description={summaryDisabled ? t.summaryEngine.noneDesc : t.detail.noSummaryDesc}
            />
            )
          ) : (
            summaries.map((sum) => {
              const headerLabel = resolveTemplateLabel(sum.template_id);
              return (
                <article key={sum.summary_id} className="card-subtle stack-sm">
                  <div className="row-between">
                    <strong className="section-label">{headerLabel}</strong>
                    <div className="row">
                      <span className="muted mono tabular-nums">
                        {sum.provider} · {sum.model_id}
                      </span>
                      <IconButton
                        shape="rectangle"
                        styleType="ghost"
                        size="small"
                        className="sd-icon-btn-compact"
                        icon={<SymIcon name="copy" size="xs" />}
                        onClick={() => void copyText(sum.markdown)}
                        title={t.detail.copySummary}
                        aria-label={t.detail.copySummary}
                      />
                      <IconButton
                        shape="rectangle"
                        styleType="ghost"
                        size="small"
                        className="sd-icon-btn-compact"
                        icon={<SymIcon name="trash" size="xs" />}
                        onClick={() => setPendingSummaryDelete(sum)}
                        title={t.detail.deleteSummary}
                        aria-label={t.detail.deleteSummary}
                      />
                    </div>
                  </div>
                  <SummaryMarkdown
                    markdown={sum.markdown}
                    headerTitle={headerLabel}
                    templateId={sum.template_id}
                    citations={sum.citations}
                    seekLabel={t.detail.playFrom}
                    onSeek={(ms) => {
                      setTab("transcript");
                      seekTo(ms);
                    }}
                  />
                  {sum.citations.length > 0 && (
                    <div className="stack-xs">
                      <button
                        type="button"
                        className="summary-evidence-toggle"
                        aria-expanded={expandedEvidence === sum.summary_id}
                        onClick={() =>
                          setExpandedEvidence((id) => (id === sum.summary_id ? null : sum.summary_id))
                        }
                      >
                        <SymIcon
                          name={expandedEvidence === sum.summary_id ? "chevron-up" : "chevron-down"}
                          size="xs"
                        />
                        <span className="tabular-nums">
                          {translate("detail.evidenceToggle", { count: sum.citations.length })}
                        </span>
                      </button>
                      {expandedEvidence === sum.summary_id && (
                        <div className="row summary-evidence-row panel-transition">
                          {sum.citations.map((c) => (
                            <button
                              key={c.segment_id}
                              type="button"
                              className="ts-chip ts-chip-compact mono tabular-nums"
                              onClick={() => {
                                setTab("transcript");
                                seekTo(c.start_ms);
                              }}
                            >
                              <SymIcon name="play" size="xs" />
                              {formatMsShort(c.start_ms)}
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </article>
              );
            })
          )}
        </section>
      )}

      <ConfirmDialog
        isOpen={pendingSummaryDelete !== null}
        title={t.detail.deleteSummaryTitle}
        description={
          pendingSummaryDelete
            ? translate("detail.deleteSummaryConfirm", {
                title: resolveTemplateLabel(pendingSummaryDelete.template_id),
              })
            : ""
        }
        confirmLabel={t.detail.deleteSummaryAction}
        cancelLabel={t.detail.cancel}
        danger
        onConfirm={() => {
          if (pendingSummaryDelete) onDeleteSummary(pendingSummaryDelete.summary_id);
        }}
        onClose={() => setPendingSummaryDelete(null)}
      />
    </div>
  );
};
