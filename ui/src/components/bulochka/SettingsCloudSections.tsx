import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  Check,
  Download,
  ExternalLink,
  FolderOpen,
  Gift,
  KeyRound,
  RefreshCw,
  ShieldCheck,
  Sparkles,
  Unplug,
} from 'lucide-react';
import { api } from '../../api/client';
import type { BulochkaStatusDto, UpdateStatusDto } from '../../api/types';
import { useI18n } from '../../i18n';
import { fmtBytes, fmtInt } from '../../utils/format';
import {
  DEFAULT_BULOCHKA_MODELS,
  RETIRED_BULOCHKA_MODELS,
  getBulochkaModelButtonLabel,
  getBulochkaModelTooltip,
  normalizeBulochkaAskModel,
} from './bulochkaModels';

export interface SettingsCloudSectionsProps {
  open: boolean;
  appVersion?: string;
  bulochkaStatus?: BulochkaStatusDto | null;
  onBulochkaChanged?: () => void;
  updateStatus?: UpdateStatusDto | null;
  onUpdateStatusChanged?: (next: UpdateStatusDto) => void;
  onNotify: (tone: 'good' | 'bad' | 'info', msg: string) => void;
}

type UpdBusyKind = 'check' | 'download' | 'launch' | 'prefs' | null;
let sharedUpdBusy: UpdBusyKind = null;
let sharedUpdLaunched = false;

export const SettingsCloudSections: React.FC<SettingsCloudSectionsProps> = ({
  open,
  appVersion,
  bulochkaStatus,
  onBulochkaChanged,
  updateStatus,
  onUpdateStatusChanged,
  onNotify,
}) => {
  const { lang, tr } = useI18n();

  const [bulLocal, setBulLocal] = useState<BulochkaStatusDto | null>(bulochkaStatus ?? null);
  const [bulKeyDraft, setBulKeyDraft] = useState('');
  const [bulBusy, setBulBusy] = useState(false);
  const bulPollTimerRef = useRef<number | null>(null);

  const clearBulPollTimer = useCallback(() => {
    if (bulPollTimerRef.current != null) {
      window.clearInterval(bulPollTimerRef.current);
      bulPollTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    if (!open) {
      clearBulPollTimer();
    }
  }, [open, clearBulPollTimer]);

  useEffect(() => {
    return () => {
      clearBulPollTimer();
    };
  }, [clearBulPollTimer]);

  const [updLocal, setUpdLocal] = useState<UpdateStatusDto | null>(updateStatus ?? null);
  const [updBusy, setUpdBusyState] = useState<UpdBusyKind>(sharedUpdBusy);
  const [updLaunched, setUpdLaunchedState] = useState<boolean>(sharedUpdLaunched);
  const setUpdBusy = useCallback((next: UpdBusyKind) => {
    sharedUpdBusy = next;
    setUpdBusyState(next);
  }, []);
  const setUpdLaunched = useCallback((next: boolean) => {
    sharedUpdLaunched = next;
    setUpdLaunchedState(next);
  }, []);

  useEffect(() => {
    if (bulochkaStatus !== undefined) setBulLocal(bulochkaStatus);
  }, [bulochkaStatus]);

  useEffect(() => {
    if (updateStatus !== undefined) setUpdLocal(updateStatus);
  }, [updateStatus]);

  const refreshUpdateStatus = async () => {
    try {
      const st = await api.getUpdateStatus();
      setUpdLocal(st);
      onUpdateStatusChanged?.(st);
    } catch {
      // ignore transient error
    }
  };

  const handleCheckUpdates = async () => {
    setUpdBusy('check');
    try {
      const st = await api.checkForUpdates();
      setUpdLocal(st);
      onUpdateStatusChanged?.(st);
      if (st.status === 'not_configured') {
        onNotify(
          'info',
          tr(
            'Ключ подписи Ed25519 ещё не привязан к этой сборке — автопроверка отключена.',
            'Ed25519 signing key is not embedded in this build yet.'
          )
        );
      } else if (st.status === 'update_available') {
        onNotify(
          'good',
          tr(`Доступна проверенная версия v${st.latest_version}`, `Verified update v${st.latest_version} available`)
        );
      } else if (st.status === 'up_to_date') {
        onNotify('good', tr('Установлена актуальная версия', 'You are on the latest version'));
      } else if (st.status === 'error' && st.error) {
        onNotify('bad', st.error);
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка проверки обновлений', 'Update check failed'));
    } finally {
      setUpdBusy(null);
    }
  };

  const handleToggleAutoCheckUpdates = async (checked: boolean) => {
    setUpdBusy('prefs');
    try {
      const st = await api.setUpdatePreferences(checked);
      setUpdLocal(st);
      onUpdateStatusChanged?.(st);
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось сохранить настройку', 'Failed to save update setting'));
    } finally {
      setUpdBusy(null);
    }
  };

  const handleDownloadUpdate = async () => {
    setUpdBusy('download');
    try {
      const st = await api.downloadUpdate();
      setUpdLocal(st);
      onUpdateStatusChanged?.(st);
      onNotify(
        'good',
        tr('Файл .msi скачан и прошёл проверку SHA-256', 'Installer .msi downloaded and verified via SHA-256')
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка загрузки обновления', 'Update download failed'));
    } finally {
      setUpdBusy(null);
    }
  };

  const handleLaunchUpdateInstaller = async () => {
    if (updLaunched || updBusy !== null) return;
    setUpdBusy('launch');
    setUpdLaunched(true);
    try {
      const st = await api.launchUpdateInstaller();
      setUpdLocal(st);
      onUpdateStatusChanged?.(st);
      onNotify(
        'info',
        tr(
          'Запущено обновление — Bulochka-h5 закроется, установит новую версию и откроется сам.',
          'Update started — Bulochka-h5 will close, install the new version, and relaunch automatically.'
        )
      );
    } catch (err: unknown) {
      setUpdLaunched(false);
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось запустить установщик', 'Failed to launch installer'));
    } finally {
      setUpdBusy(null);
    }
  };

  const handleOpenUpdatesFolder = async () => {
    try {
      await api.openUpdatesFolder();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось открыть папку', 'Failed to open updates folder'));
    }
  };

  const refreshBulochka = async (forceRefresh = false) => {
    try {
      const st = await api.bulochkaStatus(forceRefresh);
      setBulLocal(st);
      if (forceRefresh) onBulochkaChanged?.();
    } catch {
      // ignore transient error
    }
  };

  const handleBulConnect = async () => {
    const k = bulKeyDraft.trim();
    if (!k) return;
    setBulBusy(true);
    try {
      const st = await api.bulochkaConnect({ api_key: k });
      setBulLocal(st);
      setBulKeyDraft('');
      onBulochkaChanged?.();
      onNotify('good', tr('API-ключ Bulochka.gg подключён', 'Bulochka.gg API key connected'));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось подключить ключ', 'Failed to connect key'));
    } finally {
      setBulBusy(false);
    }
  };

  const handleBulBrowserConnect = async () => {
    setBulBusy(true);
    try {
      const res = await api.bulochkaStartBrowserConnect();
      const url = res.auth_url || res.open_url;
      if (url) window.open(url, '_blank', 'noopener');
      onNotify(
        'info',
        tr(
          'Открыли bulochka.gg — войдите по коду на почту, и ключ привяжется автоматически.',
          'Opened bulochka.gg — sign in via email code and your key links automatically.'
        )
      );
      let tries = 0;
      let pollBusy = false;
      clearBulPollTimer();
      const timer = window.setInterval(async () => {
        if (pollBusy) return;
        pollBusy = true;
        try {
          tries += 1;
          if (tries > 45) {
            clearBulPollTimer();
            return;
          }
          try {
            const st = await api.bulochkaStatus(true);
            if (st.connected) {
              clearBulPollTimer();
              setBulLocal(st);
              onBulochkaChanged?.();
              onNotify('good', tr('Bulochka.gg подключена!', 'Bulochka.gg connected!'));
            }
          } catch {
            // ignore
          }
        } finally {
          pollBusy = false;
        }
      }, 2500);
      bulPollTimerRef.current = timer;
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка запуска входа', 'Failed to start browser link'));
    } finally {
      setBulBusy(false);
    }
  };

  const handleBulDisconnect = async () => {
    setBulBusy(true);
    try {
      const st = await api.bulochkaDisconnect();
      setBulLocal(st);
      onBulochkaChanged?.();
      onNotify('info', tr('Ключ Bulochka.gg отключён (локальный кэш сохранён)', 'Bulochka.gg key disconnected (local cache kept)'));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка отключения', 'Disconnect failed'));
    } finally {
      setBulBusy(false);
    }
  };

  const handleBulPrefs = async (patch: { ask_model?: string; show_promo_without_key?: boolean }) => {
    try {
      const st = await api.bulochkaPreferences(patch);
      setBulLocal(st);
      onBulochkaChanged?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка сохранения настроек Bulochka.gg', 'Failed to save Bulochka.gg prefs'));
    }
  };

  useEffect(() => {
    if (open) {
      void refreshBulochka(false);
      void refreshUpdateStatus();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  const updDisplay = updLocal ?? updateStatus ?? null;
  const updNotes = updDisplay
    ? (lang === 'ru' ? updDisplay.notes_ru || updDisplay.notes_en : updDisplay.notes_en || updDisplay.notes_ru)
    : null;
  const updRepoUrl = `https://github.com/${updDisplay?.repo || 'Atatapupu/bulochka-h5'}`;

  return (
    <>
      {/* 1a. Verified Signed Updates & Security */}
      <section className="sb-street-card" style={{ gap: 10 }}>
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap', minWidth: 0 }}>
            <b style={{ fontSize: 13.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <ShieldCheck size={14} style={{ color: 'var(--accent)' }} />
              {tr('Обновления и безопасность', 'Updates & Security')}
            </b>
            <span className="pd-badge mono" style={{ fontSize: 10.5 }}>
              v{updDisplay?.current_version || appVersion || '—'}
            </span>
            {updDisplay?.status === 'update_available' ? (
              <span className="pd-badge gold" style={{ fontSize: 10.5 }}>
                {tr(`Доступна v${updDisplay.latest_version} · Ed25519 ✓`, `Update v${updDisplay.latest_version} · Ed25519 ✓`)}
              </span>
            ) : updDisplay?.status === 'up_to_date' ? (
              <span className="pd-badge green" style={{ fontSize: 10.5 }}>
                {tr('Актуальная версия', 'Up to date')}
              </span>
            ) : updDisplay?.status === 'error' ? (
              updDisplay.error?.startsWith('rollback rejected:') ? (
                <span className="pd-badge" style={{ fontSize: 10.5 }}>
                  {tr('Локальная сборка новее релиза', 'Local build newer than release')}
                </span>
              ) : (
                <span className="pd-badge" style={{ fontSize: 10.5, color: 'var(--bad, #f87171)' }}>
                  {tr('Ошибка проверки', 'Check failed')}
                </span>
              )
            ) : !updDisplay || !updDisplay.key_configured || updDisplay.status === 'not_configured' ? (
              <span className="pd-badge" style={{ fontSize: 10.5 }}>
                {tr('Ключ подписи не привязан', 'Signing key not configured')}
              </span>
            ) : (
              <span className="pd-badge" style={{ fontSize: 10.5 }}>
                {tr('Ожидание проверки', 'Not checked')}
              </span>
            )}
          </div>

          <button
            type="button"
            className="pd-btn xs"
            disabled={updBusy !== null}
            onClick={() => void handleCheckUpdates()}
          >
            <RefreshCw size={12} />
            {updBusy === 'check'
              ? tr('Проверка…', 'Checking…')
              : tr('Проверить обновления', 'Check for Updates')}
          </button>
        </div>

        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
          <a
            href={updRepoUrl}
            target="_blank"
            rel="noopener noreferrer"
            className="pd-btn xs ghost"
            style={{ textDecoration: 'none' }}
          >
            <ExternalLink size={12} />
            <span>{updDisplay?.repo || 'Atatapupu/bulochka-h5'}</span>
          </a>

          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12, cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={updDisplay?.auto_check_updates ?? false}
              disabled={updBusy === 'prefs'}
              onChange={(e) => void handleToggleAutoCheckUpdates(e.target.checked)}
            />
            <span>
              {tr(
                'Проверять обновления при запуске',
                'Check for updates on startup'
              )}
            </span>
          </label>
        </div>

        {updDisplay?.status === 'update_available' ? (
          <div
            style={{
              display: 'grid',
              gap: 8,
              padding: '10px 12px',
              borderRadius: 8,
              background: 'var(--surface-2, rgba(255,255,255,0.03))',
              border: '1px solid var(--accent-border, rgba(232,184,115,0.3))',
            }}
          >
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <b className="mono" style={{ fontSize: 13 }}>
                  v{updDisplay.latest_version}
                </b>
                {updDisplay.commit ? (
                  <span className="faint mono" style={{ fontSize: 11.5 }}>
                    commit {updDisplay.commit.slice(0, 10)}
                  </span>
                ) : null}
                {updDisplay.msi_size_bytes ? (
                  <span className="faint mono" style={{ fontSize: 11.5 }}>
                    {fmtBytes(updDisplay.msi_size_bytes, lang)}
                  </span>
                ) : null}
              </div>
              {updDisplay.release_url ? (
                <a
                  href={updDisplay.release_url}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="pd-btn xs ghost"
                  style={{ textDecoration: 'none' }}
                >
                  <ExternalLink size={12} />
                  <span>GitHub Release</span>
                </a>
              ) : null}
            </div>

            {updNotes ? (
              <div style={{ fontSize: 12.5, lineHeight: 1.45 }}>{updNotes}</div>
            ) : null}

            {updDisplay.msi_sha256 ? (
              <div className="faint mono" style={{ fontSize: 11, wordBreak: 'break-all', overflowWrap: 'anywhere' }}>
                SHA-256: {updDisplay.msi_sha256}
              </div>
            ) : null}

            <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
              {!updDisplay.downloaded_verified ? (
                <button
                  type="button"
                  className="pd-btn sm gold"
                  disabled={updBusy !== null}
                  onClick={() => void handleDownloadUpdate()}
                >
                  <Download size={13} />
                  {updBusy === 'download'
                    ? tr('Скачивание и проверка…', 'Downloading & verifying…')
                    : tr('Скачать и проверить SHA-256', 'Download & Verify SHA-256')}
                </button>
              ) : (
                <>
                  <span className="pd-badge green" style={{ fontSize: 11 }}>
                    {tr('SHA-256 подтверждён', 'SHA-256 verified')}
                  </span>
                  <button
                    type="button"
                    className="pd-btn sm gold"
                    disabled={updBusy !== null || updLaunched}
                    onClick={() => void handleLaunchUpdateInstaller()}
                  >
                    <Check size={13} />
                    {updBusy === 'launch' || updLaunched
                      ? tr('Запуск…', 'Launching…')
                      : tr('Запустить установщик (.msi)', 'Run Installer (.msi)')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn sm"
                    onClick={() => void handleOpenUpdatesFolder()}
                  >
                    <FolderOpen size={13} />
                    {tr('Открыть папку', 'Open Folder')}
                  </button>
                </>
              )}
            </div>
          </div>
        ) : null}

        {updDisplay?.status === 'error' && updDisplay.error ? (
          updDisplay.error.startsWith('rollback rejected:') ? (
            <div className="dim" style={{ fontSize: 12, overflowWrap: 'anywhere' }}>
              {(() => {
                const m = updDisplay.error?.match(/manifest\s+(\S+)\s+<\s+running\s+(\S+)/i);
                return m
                  ? tr(
                      `Установлена более свежая локальная сборка (v${m[2]} > релиз v${m[1]}) — это штатно, обновление не требуется.`,
                      `Running a newer local build (v${m[2]} > release v${m[1]}) — no update needed.`
                    )
                  : tr(
                      'Установлена более свежая локальная сборка — обновление не требуется.',
                      'Running a newer local build than the latest published release.'
                    );
              })()}
            </div>
          ) : (
            <div style={{ fontSize: 12, color: 'var(--bad, #f87171)', overflowWrap: 'anywhere' }}>
              {updDisplay.error}
            </div>
          )
        ) : null}

        <div className="faint" style={{ fontSize: 11.5, lineHeight: 1.45 }}>
          {tr(
            'Установка только вручную, каждый .msi проверяется подписью Ed25519.',
            'Manual install only; every .msi is verified with Ed25519.'
          )}
        </div>
      </section>

      {/* 1b. Bulochka.gg Integration (MTT Vychitka, 3 Models & Ask Bulochka) */}
      <section className="sb-street-card" style={{ gap: 10 }}>
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            <b style={{ fontSize: 13.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <Sparkles size={14} style={{ color: 'var(--accent)' }} />
              {tr('Интеграция Bulochka.gg (Вычитка и разбор раздач)', 'Bulochka.gg Integration (Hand Review & AI Analysis)')}
            </b>
            <span className={`pd-badge ${bulLocal?.connected ? 'green' : ''}`} style={{ fontSize: 10.5 }}>
              {bulLocal?.connected
                ? `${tr('Подключено', 'Connected')}${bulLocal.key_last4 ? ` · ••••${bulLocal.key_last4}` : ''}`
                : tr('Не подключено', 'Not connected')}
            </span>
          </div>
          {bulLocal?.connected ? (
            <div style={{ display: 'inline-flex', gap: 6 }}>
              <button
                type="button"
                className="pd-btn xs ghost"
                disabled={bulBusy}
                onClick={() => void refreshBulochka(true)}
                title={tr('Обновить баланс с bulochka.gg', 'Refresh balance from bulochka.gg')}
              >
                <RefreshCw size={12} />
                {tr('Обновить', 'Refresh')}
              </button>
              <button
                type="button"
                className="pd-btn xs ghost-danger"
                disabled={bulBusy}
                onClick={() => void handleBulDisconnect()}
              >
                <Unplug size={12} />
                {tr('Отключить', 'Disconnect')}
              </button>
            </div>
          ) : null}
        </div>

        <div className="faint" style={{ fontSize: 12, lineHeight: 1.45 }}>
          {tr(
            'Вычитка NLH-раздач (MTT и без-анте кеш 2–6max) и разбор с Булочкой.',
            'NLH leak review (MTT & no-ante Cash 2–6max) and Bulochka AI analysis.'
          )}
        </div>

        {bulLocal?.connected ? (
          <>
            <div className="bul-settings-balances">
              <div className="bul-settings-stat">
                <small>{tr('Вычитка (раздачи)', 'Hand Review hands')}</small>
                <b>{bulLocal.account?.hands_left != null ? fmtInt(bulLocal.account.hands_left) : '--'}</b>
              </div>
              <div className="bul-settings-stat">
                <small>{tr('Полные разборы', 'Full hand evals')}</small>
                <b>
                  {bulLocal.account?.eval_left != null
                    ? fmtInt(bulLocal.account.eval_left)
                    : tr('по 20 разд.', '20 hands ea.')}
                </b>
              </div>
              <div className="bul-settings-stat">
                <small>{tr('Кредиты Булочки', 'Bulochka credits')}</small>
                <b>{bulLocal.account?.credits_balance != null ? fmtInt(bulLocal.account.credits_balance) : '--'}</b>
              </div>
            </div>

            {bulLocal.account?.trial?.active && bulLocal.account.trial.neon_reward_status === 'locked_need_hands' ? (
              <div className="bul-reward-box">
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                  <span style={{ fontWeight: 700, color: 'var(--accent)', display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                    <Gift size={13} />
                    {tr(
                      `Награда триала: +${bulLocal.account.trial.neon_reward_credits ?? 5} кредитов Булочки (любые модели)`,
                      `Trial reward: +${bulLocal.account.trial.neon_reward_credits ?? 5} Bulochka credits (any model)`
                    )}
                  </span>
                  <span className="mono dim">
                    {fmtInt(bulLocal.account.trial.neon_reward_hands_done ?? 0)} / {fmtInt(bulLocal.account.trial.neon_reward_hands_need ?? 5000)}
                  </span>
                </div>
                <div className="bul-progress-track">
                  <div
                    className="bul-progress-fill"
                    style={{
                      width: `${Math.min(
                        100,
                        Math.round(
                          ((bulLocal.account.trial.neon_reward_hands_done ?? 0) /
                            Math.max(1, bulLocal.account.trial.neon_reward_hands_need ?? 5000)) *
                            100
                        )
                      )}%`,
                    }}
                  />
                </div>
              </div>
            ) : null}

            <div style={{ display: 'grid', gap: 6 }}>
              <span className="dim" style={{ fontSize: 12 }}>
                {tr('Модель Булочки по умолчанию:', 'Default Bulochka model:')}
              </span>
              <div className="bul-model-pills">
                {((bulLocal.account?.ask_models?.length
                  ? bulLocal.account.ask_models
                  : DEFAULT_BULOCHKA_MODELS
                ).filter((m) => !RETIRED_BULOCHKA_MODELS.has(m.id.toLowerCase()))).map((m) => (
                  <button
                    key={m.id}
                    type="button"
                    className={`bul-dec-chip bul-model-pill ${normalizeBulochkaAskModel(bulLocal.ask_model) === m.id ? 'active' : ''}`}
                    onClick={() => void handleBulPrefs({ ask_model: m.id })}
                    title={getBulochkaModelTooltip(m, lang)}
                  >
                    <span>{getBulochkaModelButtonLabel(m, lang)}</span>
                    <span className="faint" style={{ fontSize: 10 }}>
                      {m.credits} {tr('кр.', 'cr.')}
                    </span>
                  </button>
                ))}
              </div>
              {bulLocal.remote_error ? (
                <span style={{ fontSize: 11.5, color: 'var(--warn)' }}>{bulLocal.remote_error}</span>
              ) : null}
            </div>
          </>
        ) : (
          <div style={{ display: 'grid', gap: 8 }}>
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="pd-btn sm gold"
                disabled={bulBusy}
                onClick={() => void handleBulBrowserConnect()}
              >
                <ExternalLink size={13} />
                {tr('Подключить через bulochka.gg (1 клик)', 'Connect via bulochka.gg (1 click)')}
              </button>
              <input
                type="password"
                className="pd-input mono"
                style={{ flex: '1 1 200px', minWidth: 0, fontSize: 12.5 }}
                value={bulKeyDraft}
                onChange={(e) => setBulKeyDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && bulKeyDraft.trim()) void handleBulConnect();
                }}
                placeholder={tr('Или вставьте API-ключ vyk_…', 'Or paste API key vyk_…')}
              />
              <button
                type="button"
                className="pd-btn sm"
                disabled={bulBusy || !bulKeyDraft.trim()}
                onClick={() => void handleBulConnect()}
              >
                <KeyRound size={13} />
                {tr('Подключить', 'Connect')}
              </button>
            </div>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap', fontSize: 12 }}>
              <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, color: 'var(--dim)', cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={bulLocal?.show_promo_without_key ?? true}
                  onChange={(e) => void handleBulPrefs({ show_promo_without_key: e.target.checked })}
                />
                {tr(
                  'Показывать кнопку Bulochka.gg на подходящих NLH-раздачах без ключа',
                  'Show Bulochka.gg button on eligible NLH hands before connecting'
                )}
              </label>
              <a
                href={bulLocal?.keys_url || 'https://bulochka.gg/account#keys'}
                target="_blank"
                rel="noopener noreferrer"
                className="pd-ext-link"
              >
                {tr('Получить ключ на bulochka.gg →', 'Get key at bulochka.gg →')}
              </a>
            </div>
          </div>
        )}
      </section>
    </>
  );
};
