import React, { useCallback, useEffect, useMemo, useState } from "react";
import { Banner, Button, PasswordField, ProgressIndicator, TextField } from "@serendie/ui";
import {
  CLOUD_PROVIDERS,
  CloudKeyStatus,
  CloudProvider,
  CloudTestResult,
  DEFAULT_CLOUD_MODEL,
  HelpLinkId,
  LocalSettingsState,
  ModelItem,
  SummaryEngine,
  defaultLlmFor,
  desktopApi,
} from "../api/client";
import { Locale, useMessages } from "../i18n";
import { useTranslation } from "react-i18next";
import { useLlmRuntime } from "../hooks/useLlmRuntime";
import { QuantizationSelector, formatDownloadBytes } from "./QuantizationSelector";
import { SerendieSelect, StatusBadge, SymIcon, SymbolName } from "./SerendieControls";

const PROVIDER_LABEL: Record<Exclude<CloudProvider, "custom">, string> = {
  openai: "OpenAI API",
  anthropic: "Anthropic API",
  gemini: "Google Gemini API",
  openrouter: "OpenRouter",
  cerebras: "Cerebras",
};

const CLOUD_MODEL_PRESETS: Record<CloudProvider, string[]> = {
  gemini: [DEFAULT_CLOUD_MODEL.gemini, "gemini-3.5-flash-lite"],
  openai: [DEFAULT_CLOUD_MODEL.openai, "gpt-5.4"],
  anthropic: [DEFAULT_CLOUD_MODEL.anthropic, "claude-haiku-5-5"],
  openrouter: [DEFAULT_CLOUD_MODEL.openrouter, "google/gemini-3.8-flash", "anthropic/claude-sonnet-5.5"],
  cerebras: ["qwen-3.8-27b", "gpt-oss-120b", "inkling-2-small"],
  custom: ["text-basic", "text-standard", "text-premium"],
};

const CUSTOM_ENDPOINT_PRESETS: { id: string; label: string; baseUrl: string; modelId: string; requestsPerMinute: number }[] = [
  {
    id: "dhu",
    label: "DHU Campus Portal",
    baseUrl: "https://api.reality-science.com/v1",
    modelId: "text-standard",
    // Applied by default in settings.rs (KNOWN_RATE_LIMITS).
    requestsPerMinute: 6,
  },
];

interface SummaryEngineCardProps {
  locale: Locale;
  settings: LocalSettingsState;
  models: ModelItem[];
  onUpdateSettings: (patch: Partial<LocalSettingsState>) => void;
  workerReady: boolean;
  onboarding?: boolean;
  selectedLlmQuantization?: string;
  onChangeLlmQuantization?: (modelId: string, quantId: string) => void;
}

/** Choose the summarizer: the built-in llama.cpp AI, a cloud API (key in the OS secure store),
 * or none. */
export const SummaryEngineCard: React.FC<SummaryEngineCardProps> = ({
  locale,
  settings,
  models,
  onUpdateSettings,
  workerReady,
  onboarding,
  selectedLlmQuantization,
  onChangeLlmQuantization,
}) => {
  const t = useMessages().summaryEngine;
  const { t: translate } = useTranslation();
  const engine = settings.summaryEngine;
  const provider = (CLOUD_PROVIDERS as string[]).includes(settings.cloudProvider)
    ? (settings.cloudProvider as CloudProvider)
    : "openai";

  const [keys, setKeys] = useState<CloudKeyStatus[]>([]);
  const [keyDraft, setKeyDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<CloudTestResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [localLlmQuantByModel, setLocalLlmQuantByModel] = useState<Record<string, string>>({});

  const loadKeys = useCallback(async () => {
    try {
      setKeys(await desktopApi.listCloudApiKeys());
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    if (engine === "cloud") void loadKeys();
  }, [engine, loadKeys]);

  const choose = (next: SummaryEngine) => {
    setError(null);
    const current = models.find((m) => m.model_id === settings.defaultLlmModel);
    // Keep a model the built-in AI can run.
    onUpdateSettings(
      next !== "builtin" || current?.category === "llm"
        ? { summaryEngine: next }
        : { summaryEngine: next, defaultLlmModel: defaultLlmFor(settings.aiProfile === "local_light") }
    );
  };

  const chooseProvider = (next: CloudProvider) => {
    setKeyDraft("");
    setTestResult(null);
    onUpdateSettings({ cloudProvider: next, cloudModelId: DEFAULT_CLOUD_MODEL[next] });
  };

  const runConnectionTest = async () => {
    const modelId = (settings.cloudModelId || DEFAULT_CLOUD_MODEL[provider]).trim();
    const baseUrl = provider === "custom" ? settings.cloudBaseUrl.trim() : null;
    if (!workerReady || !modelId || (provider === "custom" && !baseUrl)) return;
    setTesting(true);
    setTestResult(null);
    setError(null);
    try {
      const res = await desktopApi.testCloudLlmConnection(provider, modelId, baseUrl, locale);
      setTestResult(res);
    } catch (e) {
      setTestResult({
        ok: false,
        provider,
        model_id: modelId,
        latency_ms: 0,
        message: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setTesting(false);
    }
  };

  const saveKey = async () => {
    setBusy(true);
    setTestResult(null);
    setError(null);
    try {
      await desktopApi.setCloudApiKey(provider, keyDraft, locale);
      setKeyDraft("");
      await loadKeys();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const removeKey = async () => {
    setBusy(true);
    setTestResult(null);
    setError(null);
    try {
      await desktopApi.deleteCloudApiKey(provider, locale);
      await loadKeys();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const llmModels = useMemo(() => models.filter((m) => m.category === "llm"), [models]);
  const llmOptions = useMemo(
    () => llmModels.map((m) => ({ value: m.model_id, label: m.display_name })),
    [llmModels]
  );
  const providerOptions = useMemo(
    () =>
      CLOUD_PROVIDERS.map((p) => ({
        value: p,
        label: p === "custom" ? t.customProviderLabel : PROVIDER_LABEL[p],
      })),
    [t.customProviderLabel]
  );

  const selectedLlm = llmModels.find((m) => m.model_id === settings.defaultLlmModel) ?? null;
  const activeLlmQuant = selectedLlm
    ? selectedLlmQuantization ??
      localLlmQuantByModel[selectedLlm.model_id] ??
      selectedLlm.selected_quantization ??
      selectedLlm.available_quantizations.find((q) => q.is_default)?.id ??
      selectedLlm.available_quantizations[0]?.id ??
      "q4_k_m"
    : "q4_k_m";
  const llmQuantDiffers = Boolean(
    selectedLlm &&
      selectedLlm.state === "installed" &&
      activeLlmQuant !== selectedLlm.selected_quantization
  );
  const handleSelectLlmQuant = (modelId: string, quantId: string) => {
    setLocalLlmQuantByModel((prev) => ({ ...prev, [modelId]: quantId }));
    onChangeLlmQuantization?.(modelId, quantId);
  };
  const knownRateLimit =
    provider === "custom"
      ? CUSTOM_ENDPOINT_PRESETS.find((p) => p.baseUrl === settings.cloudBaseUrl.trim().replace(/\/+$/, ""))
          ?.requestsPerMinute
      : undefined;
  const keyConfigured = keys.find((k) => k.provider === provider)?.configured ?? false;

  const options: {
    id: SummaryEngine;
    title: string;
    desc: string;
    icon: SymbolName;
    iconClass: string;
  }[] = [
    {
      id: "builtin",
      title: t.builtinTitle,
      desc: t.builtinDesc,
      icon: "sparkles",
      iconClass: "sd-icon-positive",
    },
    {
      id: "cloud",
      title: t.cloudTitle,
      desc: t.cloudDesc,
      icon: "cloud",
      iconClass: "sd-icon-primary",
    },
    {
      id: "none",
      title: t.noneTitle,
      desc: t.noneDesc,
      icon: "close-circle",
      iconClass: "sd-icon-muted",
    },
  ];

  const modelState = (m: ModelItem) =>
    m.state === "installed"
      ? t.modelReady
      : m.state === "downloading" || m.state === "verifying"
        ? translate("summaryEngine.modelDownloading", { pct: Math.round(m.progress * 100) })
        : t.modelMissing;

  return (
    <div className="stack-sm">
      <div className="grid-auto">
        {options.map((o) => {
          const selected = engine === o.id;
          return (
            <button
              key={o.id}
              type="button"
              aria-pressed={selected}
              className={`card-interactive stack-xs${selected ? " selected" : ""}`}
              onClick={() => choose(o.id)}
            >
              <div className="row section-label">
                <SymIcon name={o.icon} size="sm" className={o.iconClass} />
                <span>{o.title}</span>
              </div>
              <div className="muted">{o.desc}</div>
            </button>
          );
        })}
      </div>

      {!workerReady && engine !== "none" && !onboarding && (
        <p className="muted">{t.settingsHint}</p>
      )}

      {engine === "builtin" && (
        <div className="card-subtle stack-sm">
          <div className="row-md row-end">
            <div className="sd-field-flex">
              <SerendieSelect
                id="summary-builtin-model"
                label={t.llmModel}
                items={llmOptions}
                value={settings.defaultLlmModel}
                onChange={(val) => onUpdateSettings({ defaultLlmModel: val })}
              />
            </div>
            {selectedLlm && (!onboarding || (selectedLlm.state === "installed" && !llmQuantDiffers)) && (
              <div className="row">
                <StatusBadge
                  tone={selectedLlm.state === "installed" && !llmQuantDiffers ? "positive" : "notice"}
                  tabular
                >
                  {llmQuantDiffers ? t.modelMissing : modelState(selectedLlm)}
                </StatusBadge>
              </div>
            )}
          </div>
          {selectedLlm && t.builtinModelNotes[selectedLlm.model_id] && (
            <div className="muted">{t.builtinModelNotes[selectedLlm.model_id]}</div>
          )}
          {onboarding && selectedLlm && selectedLlm.available_quantizations.length > 0 && (
            <QuantizationSelector
              locale={locale}
              modelId={`onboarding-${selectedLlm.model_id}`}
              category="llm"
              options={selectedLlm.available_quantizations}
              value={activeLlmQuant}
              disabled={selectedLlm.state === "downloading" || selectedLlm.state === "verifying"}
              onChange={(quantId) => handleSelectLlmQuant(selectedLlm.model_id, quantId)}
            />
          )}
        </div>
      )}

      {engine === "cloud" && (
        <div className="card-subtle stack-sm">
          <div className="grid-2 row-end">
            <SerendieSelect
              id="summary-cloud-provider"
              size="medium"
              label={t.provider}
              items={providerOptions}
              value={provider}
              onChange={(val) => chooseProvider(val as CloudProvider)}
            />
            <TextField
              id="summary-cloud-model"
              fullWidth
              label={t.modelId}
              className="mono"
              value={settings.cloudModelId}
              onChange={(e) => {
                setTestResult(null);
                onUpdateSettings({ cloudModelId: e.target.value });
              }}
              placeholder={DEFAULT_CLOUD_MODEL[provider]}
            />
          </div>

          {provider === "custom" && (
            <div className="stack-xs">
              <TextField
                id="summary-cloud-base-url"
                fullWidth
                label={t.baseUrl}
                className="mono"
                value={settings.cloudBaseUrl}
                onChange={(e) => {
                  setTestResult(null);
                  onUpdateSettings({ cloudBaseUrl: e.target.value });
                }}
                placeholder={t.baseUrlPlaceholder}
              />
              <div className="row" role="group" aria-label={t.endpointPresetsLabel}>
                <span className="muted">{t.endpointPresetsLabel}:</span>
                {CUSTOM_ENDPOINT_PRESETS.map((preset) => {
                  const active = settings.cloudBaseUrl.trim().replace(/\/+$/, "") === preset.baseUrl;
                  return (
                    <button
                      key={preset.id}
                      type="button"
                      className={`toggle-chip${active ? " active" : ""}`}
                      aria-pressed={active}
                      onClick={() => {
                        setTestResult(null);
                        onUpdateSettings({
                          cloudBaseUrl: preset.baseUrl,
                          cloudModelId: settings.cloudModelId.trim() || preset.modelId,
                        });
                      }}
                    >
                      {preset.label}
                    </button>
                  );
                })}
              </div>
              <div className="muted">{t.baseUrlHint}</div>
            </div>
          )}

          <div className="row" role="group" aria-label={t.modelPresetsLabel}>
            <span className="muted">{t.modelPresetsLabel}:</span>
            {CLOUD_MODEL_PRESETS[provider].map((presetModel) => {
              const active = settings.cloudModelId === presetModel;
              return (
                <button
                  key={presetModel}
                  type="button"
                  className={`toggle-chip mono${active ? " active" : ""}`}
                  aria-pressed={active}
                  onClick={() => {
                    setTestResult(null);
                    onUpdateSettings({ cloudModelId: presetModel });
                  }}
                >
                  {presetModel}
                </button>
              );
            })}
          </div>

          <div className="stack-xs">
            <TextField
              id="summary-cloud-rate-limit"
              fullWidth
              type="number"
              min={1}
              max={10000}
              label={t.rateLimit}
              className="mono tabular-nums"
              value={settings.cloudRequestsPerMinute ?? ""}
              onChange={(e) => {
                const n = Math.floor(Number(e.target.value));
                onUpdateSettings({ cloudRequestsPerMinute: n >= 1 ? Math.min(n, 10000) : null });
              }}
              placeholder={knownRateLimit ? String(knownRateLimit) : t.rateLimitNone}
            />
            <div className="muted">
              {knownRateLimit
                ? t.rateLimitKnownHint.replace("{count}", String(knownRateLimit))
                : t.rateLimitHint}
            </div>
          </div>

          <div className="stack-xs">
            <div className="row">
              <label htmlFor="summary-cloud-key" className="sd-field-label">
                {t.apiKey}
              </label>
              <StatusBadge tone={keyConfigured ? "positive" : "notice"} size="small">
                {keyConfigured ? t.apiKeySaved : t.apiKeyNotSaved}
              </StatusBadge>
            </div>
            <div className="row">
              <div className="sd-field-flex">
                <PasswordField
                  id="summary-cloud-key"
                  fullWidth
                  autoComplete="off"
                  spellCheck={false}
                  className="mono"
                  value={keyDraft}
                  placeholder={t.apiKeyPlaceholder}
                  onChange={(e) => setKeyDraft(e.target.value)}
                />
              </div>
              <Button
                type="button"
                styleType="filled"
                size="medium"
                disabled={busy || !keyDraft.trim()}
                onClick={() => void saveKey()}
              >
                {t.save}
              </Button>
              {keyConfigured && (
                <>
                  <Button
                    type="button"
                    styleType="outlined"
                    size="medium"
                    disabled={
                      busy ||
                      testing ||
                      !workerReady ||
                      (provider === "custom" && !settings.cloudBaseUrl.trim())
                    }
                    onClick={() => void runConnectionTest()}
                  >
                    {testing ? t.testingConnection : t.testConnection}
                  </Button>
                  <Button
                    type="button"
                    styleType="outlined"
                    size="medium"
                    disabled={busy || testing}
                    onClick={() => void removeKey()}
                  >
                    {t.remove}
                  </Button>
                </>
              )}
              {provider !== "custom" && (
                <Button
                  type="button"
                  styleType="outlined"
                  size="medium"
                  leftIcon={<SymIcon name="external-link" size="xs" />}
                  onClick={() => void desktopApi.openHelpLink(`${provider}_keys` as HelpLinkId)}
                >
                  {t.getKey}
                </Button>
              )}
            </div>
            <div className="muted">{t.keyNote}</div>
            {testResult && (
              <div className="row">
                <StatusBadge tone={testResult.ok ? "positive" : "negative"} size="small" tabular>
                  {testResult.ok
                    ? translate("summaryEngine.testSuccess", { ms: testResult.latency_ms })
                    : translate("summaryEngine.testFailed", { message: testResult.message })}
                </StatusBadge>
              </div>
            )}
          </div>
        </div>
      )}

      {error && (
        <Banner
          type="error"
          title={translate("common.error")}
          description={error}
        />
      )}
    </div>
  );
};

export function BuiltinRuntimeRow({ locale, runtime, statusOnly = false }: {
  locale: Locale;
  runtime: ReturnType<typeof useLlmRuntime>;
  statusOnly?: boolean;
}) {
  const msgs = useMessages();
  const t = msgs.summaryEngine;
  const { t: translate } = useTranslation();
  return (
    <div className="stack-xs">
      <div className="row-between">
        <div className="stack-xs">
          <span className="section-label">{t.runtimeTitle}</span>
          {runtime.installed && (
            <span className="muted">
              {runtime.status?.cpu_fallback
                ? msgs.summaryEngine.runtimeCpuFallback
                : msgs.models.python.ready}
            </span>
          )}
          {!runtime.installed && !runtime.active && runtime.status?.supported && (
            <span className="muted tabular-nums">
              {statusOnly
                ? `${msgs.models.python.missingStatus}（${formatDownloadBytes(runtime.status.total_bytes)}）`
                : translate("summaryEngine.runtimeHint", { size: formatDownloadBytes(runtime.status.total_bytes) })}
            </span>
          )}
        </div>
        {!statusOnly && runtime.status && !runtime.installed && !runtime.active && runtime.status.supported && (
          <Button
            type="button"
            styleType="outlined"
            size="small"
            leftIcon={<SymIcon name="download" size="xs" />}
            onClick={() => void runtime.start()}
          >
            {t.installRuntime}
          </Button>
        )}
      </div>
      {(runtime.active || runtime.error || runtime.status?.state === "failed" || runtime.status?.supported === false) && (
        <LlmRuntimeProgress locale={locale} runtime={runtime} />
      )}
    </div>
  );
}

/** Download progress of the built-in AI engine (llama.cpp), or why it is unavailable. */
export const LlmRuntimeProgress: React.FC<{
  locale: Locale;
  runtime: ReturnType<typeof useLlmRuntime>;
}> = ({ locale, runtime }) => {
  const t = useMessages().summaryEngine;
  const { t: translate } = useTranslation();
  const st = runtime.status;
  const err = runtime.error ?? (st?.state === "failed" ? st.error : null);
  if (err) {
    return (
      <Banner
        type="error"
        title={translate("summaryEngine.setupFailed")}
        description={translate("summaryEngine.runtimeFailed", { error: err })}
      />
    );
  }
  if (!st) return null;
  if (!st.supported) return <div className="muted">{t.runtimeUnsupported}</div>;
  if (runtime.active) {
    const pct = st.total_bytes ? Math.floor((st.downloaded_bytes / st.total_bytes) * 100) : 0;
    return (
      <div className="stack-xs">
        <div className="row-between">
          <span className="muted mono tabular-nums">
            {translate("summaryEngine.runtimeDownloading", {
              done: formatDownloadBytes(st.downloaded_bytes),
              total: formatDownloadBytes(st.total_bytes),
            })}
          </span>
          <Button type="button" styleType="outlined" size="small" onClick={() => void runtime.cancel()}>
            {t.cancel}
          </Button>
        </div>
        <ProgressIndicator type="linear" size="small" value={pct} max={100} className="sd-progress-full" />
      </div>
    );
  }
  if (st.state === "installed") return null;
  return (
    <div className="muted tabular-nums">{translate("summaryEngine.runtimeHint", { size: formatDownloadBytes(st.total_bytes) })}</div>
  );
};
