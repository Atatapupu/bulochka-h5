import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Download,
  ExternalLink,
  FolderOpen,
  Gift,
  KeyRound,
  RefreshCw,
  RotateCcw,
  Save,
  Search,
  ShieldCheck,
  Sparkles,
  Trash2,
  Unplug,
  Upload,
} from 'lucide-react';
import { api } from '../api/client';
import type {
  AliasDto,
  BulochkaStatusDto,
  CustomStatDto,
  PopupConflictPolicy,
  PopupSummaryDto,
  ResearchPresetDto,
  SizingBucketsConfig,
  UpdateStatusDto,
} from '../api/types';
import { useI18n } from '../i18n';
import { useTheme, type UiTheme } from '../theme';
import { cleanPath, cleanText, fileBasename, fmtBytes, fmtInt } from '../utils/format';
import { buildBulochkaPackFilename } from '../utils/packFilename';
import { getUiPref, setUiPref, subscribeUiPrefs } from '../utils/uiPrefs';
import {
  APP_ZOOM_PRESETS,
  getCurrentAppZoom,
  setAppZoom,
  stepAppZoom,
  subscribeAppZoom,
} from '../utils/appZoom';
import {
  POPUP_DECIMALS_EVENT,
  readStoredPopupDecimals,
  writeStoredPopupDecimals,
  type PopupDecimals,
} from '../views/PopupsView';
import { Modal } from './Modal';
import { PdSelect } from './PdSelect';
import { PopupConflictModal } from './popups/PopupConflictModal';
import {
  DEFAULT_BULOCHKA_MODELS,
  RETIRED_BULOCHKA_MODELS,
  getBulochkaModelButtonLabel,
  getBulochkaModelTooltip,
  normalizeBulochkaAskModel,
} from './bulochka/bulochkaModels';

const DEFAULT_POSTFLOP_EDGES = [25, 40, 60, 90, 110, 175];
const DEFAULT_PREFLOP_BB_EDGES = [2, 2.5, 3, 4, 5, 7];

function parseNumericEdges(raw: string, integerOnly: boolean): number[] {
  const trimmed = raw.trim();
  if (!trimmed) return [];
  // Support European decimal commas when users type `"2; 2,5; 3"` or `"2 2,5 3"` while preserving `"2, 2.5, 3"`
  const tokens = /[;\s]/.test(trimmed) && !/,\s/.test(trimmed)
    ? trimmed.split(/[;\s]+/).map((s) => s.replace(',', '.'))
    : trimmed.split(/[\s,;]+/);
  const nums = tokens
    .map((s) => Number(s.trim().replace(',', '.')))
    .filter((v) => Number.isFinite(v) && v > 0 && v <= (integerOnly ? 5000 : 500))
    .map((v) => (integerOnly ? Math.round(v) : Math.round(v * 100) / 100));
  const uniq = Array.from(new Set(nums)).sort((a, b) => a - b);
  return uniq.slice(0, 16);
}

function previewEdgeLabels(edges: number[], unit: '%' | 'bb'): string[] {
  if (edges.length === 0) return [];
  const out: string[] = [`≤${edges[0]}${unit}`];
  for (let i = 0; i < edges.length - 1; i++) {
    out.push(`${edges[i]}–${edges[i + 1]}${unit}`);
  }
  out.push(`${edges[edges.length - 1]}${unit}+`);
  return out;
}

interface SettingsModalProps {
  open: boolean;
  onClose: () => void;
  appVersion?: string;
  h2nConfigPath: string;
  onChangeH2nConfigPath: (next: string) => void;
  bulochkaStatus?: BulochkaStatusDto | null;
  onBulochkaChanged?: () => void;
  updateStatus?: UpdateStatusDto | null;
  onUpdateStatusChanged?: (next: UpdateStatusDto) => void;
  onPopupsChanged?: (selectPopupId?: number) => void;
  onSizingChanged?: () => void;
  onPresetsChanged?: () => void;
  onSubjectsChanged?: () => void;
  onCatalogChanged?: () => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const SettingsModal: React.FC<SettingsModalProps> = ({
  open,
  onClose,
  appVersion,
  h2nConfigPath,
  onChangeH2nConfigPath,
  bulochkaStatus,
  onBulochkaChanged,
  updateStatus,
  onUpdateStatusChanged,
  onPopupsChanged,
  onSizingChanged,
  onPresetsChanged,
  onSubjectsChanged,
  onCatalogChanged,
  onNotify,
}) => {
  const { lang, setLang, tr } = useI18n();
  const { theme, setTheme } = useTheme();
  const [popupDecimals, setPopupDecimalsState] = useState<PopupDecimals>(() =>
    readStoredPopupDecimals()
  );
  const [appZoom, setAppZoomState] = useState<number>(() => getCurrentAppZoom());

  useEffect(() => {
    const syncDecimals = () => setPopupDecimalsState(readStoredPopupDecimals());
    const unsubPrefs = subscribeUiPrefs(syncDecimals);
    window.addEventListener(POPUP_DECIMALS_EVENT, syncDecimals);
    setAppZoomState(getCurrentAppZoom());
    const unsubZoom = subscribeAppZoom(setAppZoomState);
    return () => {
      unsubPrefs();
      unsubZoom();
      window.removeEventListener(POPUP_DECIMALS_EVENT, syncDecimals);
    };
  }, []);

  const [popups, setPopups] = useState<PopupSummaryDto[]>([]);
  const [selectedPopupIds, setSelectedPopupIds] = useState<Set<number>>(new Set());
  const [popupSearch, setPopupSearch] = useState('');
  const [presets, setPresets] = useState<ResearchPresetDto[]>([]);
  const [selectedPresetIds, setSelectedPresetIds] = useState<Set<number>>(new Set());
  const [presetSearch, setPresetSearch] = useState('');
  const [aliases, setAliases] = useState<AliasDto[]>([]);
  const [customStats, setCustomStats] = useState<CustomStatDto[]>([]);
  const [customStatSearch, setCustomStatSearch] = useState('');
  const [deleteModeSection, setDeleteModeSection] = useState<'popups' | 'presets' | 'custom_stats' | null>(null);
  const [deletePopupIds, setDeletePopupIds] = useState<Set<number>>(new Set());
  const [deletePresetIds, setDeletePresetIds] = useState<Set<number>>(new Set());
  const [deleteCustomStatIds, setDeleteCustomStatIds] = useState<Set<string>>(new Set());
  const [incCustomStats, setIncCustomStats] = useState(true);
  const [incResearchPresets, setIncResearchPresets] = useState(true);
  const [incAliases, setIncAliases] = useState(true);
  const [incSizing, setIncSizing] = useState(true);
  const [busyExport, setBusyExport] = useState(false);
  const [busyImport, setBusyImport] = useState(false);
  const [busyStarter, setBusyStarter] = useState(false);
  const [pendingDelete, setPendingDelete] = useState<
    | { kind: 'popup'; item: PopupSummaryDto }
    | { kind: 'preset'; item: ResearchPresetDto }
    | { kind: 'custom_stat'; item: CustomStatDto }
    | { kind: 'popups_batch'; ids: number[] }
    | { kind: 'presets_batch'; ids: number[] }
    | { kind: 'custom_stats_batch'; ids: string[] }
    | null
  >(null);
  const [deletingItem, setDeletingItem] = useState(false);
  const [popupConflictPref, setPopupConflictPref] = useState<'ask' | PopupConflictPolicy>(() =>
    getUiPref<'ask' | PopupConflictPolicy>('h2n5:popup-import-conflict-policy', 'ask')
  );
  const [pendingPackConflict, setPendingPackConflict] = useState<{
    filePath: string;
    conflicts: string[];
    customStatConflicts?: string[];
    presetConflicts?: string[];
    aliasConflicts?: string[];
    sizingBucketsConflict?: boolean;
  } | null>(null);

  const [postflopDraft, setPostflopDraft] = useState(DEFAULT_POSTFLOP_EDGES.join(', '));
  const [preflopDraft, setPreflopDraft] = useState(DEFAULT_PREFLOP_BB_EDGES.join(', '));
  const [savingSizing, setSavingSizing] = useState(false);

  const [h2nDraft, setH2nDraft] = useState(h2nConfigPath);
  const [h2nConnected, setH2nConnected] = useState(Boolean(h2nConfigPath.trim()));

  // Bulochka.gg integration state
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

  // Verified updates state
  const [updLocal, setUpdLocal] = useState<UpdateStatusDto | null>(updateStatus ?? null);
  const [updBusy, setUpdBusy] = useState<'check' | 'download' | 'launch' | 'prefs' | null>(null);
  const [updLaunched, setUpdLaunched] = useState(false);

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

  const refreshData = async (preserveSelection = false) => {
    try {
      const [pRes, sRes, prRes, csRes, alRes] = await Promise.all([
        api.listPopups(),
        api.getSettings(),
        api.listResearchPresets().catch(() => ({ presets: [] as ResearchPresetDto[] })),
        api.listCustomStats().catch(() => ({ stats: [] as CustomStatDto[] })),
        api.listAliases().catch(() => ({ aliases: [] as AliasDto[] })),
      ]);
      const validPopupIds = new Set(pRes.popups.map((p) => p.popup_id));
      const validPresetIds = new Set(prRes.presets.map((p) => p.preset_id));
      const validStatIds = new Set(csRes.stats.map((s) => s.stat_id));
      setPopups(pRes.popups);
      setSelectedPopupIds((prev) => {
        if (!preserveSelection) return new Set(validPopupIds);
        const next = new Set<number>();
        prev.forEach((id) => {
          if (validPopupIds.has(id)) next.add(id);
        });
        return next;
      });
      setDeletePopupIds((prev) => {
        const next = new Set<number>();
        prev.forEach((id) => {
          if (validPopupIds.has(id)) next.add(id);
        });
        return next;
      });
      setPresets(prRes.presets);
      setSelectedPresetIds((prev) => {
        if (!preserveSelection) return new Set(validPresetIds);
        const next = new Set<number>();
        prev.forEach((id) => {
          if (validPresetIds.has(id)) next.add(id);
        });
        return next;
      });
      setDeletePresetIds((prev) => {
        const next = new Set<number>();
        prev.forEach((id) => {
          if (validPresetIds.has(id)) next.add(id);
        });
        return next;
      });
      setCustomStats(csRes.stats);
      setDeleteCustomStatIds((prev) => {
        const next = new Set<string>();
        prev.forEach((id) => {
          if (validStatIds.has(id)) next.add(id);
        });
        return next;
      });
      setAliases(alRes.aliases);
      const dir = (sRes.h2n_config_dir ?? '').trim();
      setH2nDraft(dir);
      setH2nConnected(Boolean(dir));
      if (sRes.sizing_buckets) {
        setPostflopDraft(sRes.sizing_buckets.postflop_pot_edges.join(', '));
        setPreflopDraft(sRes.sizing_buckets.preflop_bb_edges.join(', '));
      }
    } catch {
      // ignore transient error
    }
  };

  useEffect(() => {
    if (open) {
      setDeleteModeSection(null);
      setDeletePopupIds(new Set());
      setDeletePresetIds(new Set());
      setDeleteCustomStatIds(new Set());
      void refreshData();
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

  const parsedPostflop = useMemo(() => parseNumericEdges(postflopDraft, true), [postflopDraft]);
  const parsedPreflop = useMemo(() => parseNumericEdges(preflopDraft, false), [preflopDraft]);
  const postflopPreview = useMemo(() => previewEdgeLabels(parsedPostflop, '%'), [parsedPostflop]);
  const preflopPreview = useMemo(() => previewEdgeLabels(parsedPreflop, 'bb'), [parsedPreflop]);

  const handleExportPack = async (
    overridePopupIds?: number[],
    defaultLabel?: string,
    overridePresetIds?: number[]
  ) => {
    setBusyExport(true);
    try {
      const singlePopup = overridePopupIds !== undefined;
      const singlePreset = overridePresetIds !== undefined;
      const ids = singlePopup ? overridePopupIds : singlePreset ? [] : Array.from(selectedPopupIds);
      const presetIds = singlePreset
        ? overridePresetIds
        : singlePopup
          ? []
          : incResearchPresets
            ? Array.from(selectedPresetIds)
            : [];
      const includePresets = singlePreset ? true : singlePopup ? false : incResearchPresets && presetIds.length > 0;
      const reqBase = {
        popup_ids: ids,
        include_all_popups: false,
        include_custom_stats: singlePopup || singlePreset ? false : incCustomStats,
        auto_include_popup_custom_stats: true,
        include_sizing_buckets: singlePopup || singlePreset ? false : incSizing,
        include_research_presets: includePresets,
        preset_ids: includePresets ? presetIds : undefined,
        include_aliases: singlePopup || singlePreset ? false : incAliases,
        pack_name: defaultLabel,
      };
      const previewRes = await api.exportConfigPack({
        ...reqBase,
        output_path: null,
      });
      const jsonStr = JSON.stringify(previewRes.pack ?? {}, null, 2);
      const kind: 'Popup' | 'Config' | 'Presets' = singlePopup
        ? 'Popup'
        : singlePreset
          ? 'Presets'
          : 'Config';
      const defaultFileName = buildBulochkaPackFilename({
        kind,
        label: defaultLabel ?? 'Config',
        contentJson: jsonStr,
      });
      const saveDlg = await api.saveFile({
        title: tr('Экспорт пакета настроек (.pdpack.json)', 'Export Config Pack (.pdpack.json)'),
        default_name: defaultFileName,
        filters: [
          { name: 'Bulochka-h5 Pack (.pdpack.json)', extensions: ['json'] },
        ],
      });
      if (saveDlg.cancelled) return;

      const outputPath = saveDlg.path ?? null;
      const res = outputPath
        ? await api.exportConfigPack({
            ...reqBase,
            output_path: outputPath,
          })
        : previewRes;

      if (!outputPath && previewRes.pack) {
        const blob = new Blob([jsonStr], { type: 'application/json' });
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = defaultFileName;
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
      }

      onNotify(
        'good',
        tr(
          `Экспортировано: попапов ${res.popups_count}, алиасов ${res.aliases_count ?? 0}, статов ${res.custom_stats_count}, шаблонов ${res.research_presets_count} (${fmtBytes(res.bytes_written, lang)})`,
          `Exported: ${res.popups_count} popups, ${res.aliases_count ?? 0} aliases, ${res.custom_stats_count} stats, ${res.research_presets_count} templates (${fmtBytes(res.bytes_written, lang)})`
        )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка экспорта настроек', 'Failed to export config pack')
      );
    } finally {
      setBusyExport(false);
    }
  };

  const executeImportPack = async (filePath: string, policy: PopupConflictPolicy) => {
    setBusyImport(true);
    try {
      const res = await api.importConfigPack({
        file_path: filePath,
        import_popups: true,
        import_custom_stats: true,
        import_sizing_buckets: true,
        import_research_presets: true,
        import_aliases: true,
        popup_conflict_policy: policy,
      });
      await refreshData();
      setPendingPackConflict(null);
      if (res.popups_imported > 0) {
        onPopupsChanged?.(res.first_popup_id ?? undefined);
      }
      if (res.custom_stats_imported > 0) {
        onCatalogChanged?.();
      }
      if (res.research_presets_imported > 0) {
        onPresetsChanged?.();
      }
      if ((res.aliases_imported ?? 0) > 0) {
        onSubjectsChanged?.();
      }
      if (res.sizing_buckets_updated) {
        onSizingChanged?.();
      }
      const renamed = res.popups_renamed ?? 0;
      const updated = res.popups_updated ?? 0;
      const skipped = res.popups_skipped ?? 0;
      const conflictNote: string[] = [];
      if (renamed > 0) conflictNote.push(tr(`копий: ${renamed}`, `copies: ${renamed}`));
      if (updated > 0) conflictNote.push(tr(`обновлено: ${updated}`, `updated: ${updated}`));
      if (skipped > 0) conflictNote.push(tr(`пропущено: ${skipped}`, `skipped: ${skipped}`));
      const popupSuffix = conflictNote.length > 0 ? ` (${conflictNote.join(', ')})` : '';
      onNotify(
        'good',
        tr(
          `Импортировано: попапов ${res.popups_imported}${popupSuffix}, алиасов ${res.aliases_imported ?? 0}, статов ${res.custom_stats_imported}, шаблонов ${res.research_presets_imported}${res.sizing_buckets_updated ? ', сайзинги обновлены' : ''}`,
          `Imported: ${res.popups_imported} popups${popupSuffix}, ${res.aliases_imported ?? 0} aliases, ${res.custom_stats_imported} stats, ${res.research_presets_imported} templates${res.sizing_buckets_updated ? ', sizing updated' : ''}`
        )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка импорта пакета', 'Failed to import config pack')
      );
    } finally {
      setBusyImport(false);
    }
  };

  const handleImportPack = async () => {
    setBusyImport(true);
    try {
      const pick = await api.pickFiles({
        title: tr('Импорт пакета настроек (.pdpack.json)', 'Import Config Pack (.pdpack.json)'),
        multiple: false,
        filters: [{ name: 'Bulochka-h5 Pack / JSON', extensions: ['json'] }],
      });
      if (pick.cancelled || pick.paths.length === 0) return;
      const filePath = pick.paths[0];
      if (popupConflictPref === 'ask') {
        const dryRes = await api.importConfigPack({
          file_path: filePath,
          import_popups: true,
          import_custom_stats: true,
          import_sizing_buckets: true,
          import_research_presets: true,
          import_aliases: true,
          dry_run: true,
        });
        const conflicts = dryRes.conflicting_popup_names ?? [];
        const customStatConflicts = dryRes.conflicting_custom_stat_ids ?? [];
        const presetConflicts = dryRes.conflicting_preset_names ?? [];
        const aliasConflicts = dryRes.conflicting_alias_names ?? [];
        const sizingBucketsConflict = Boolean(dryRes.sizing_buckets_conflict);
        const total =
          dryRes.total_conflicts ??
          conflicts.length +
            customStatConflicts.length +
            presetConflicts.length +
            aliasConflicts.length +
            (sizingBucketsConflict ? 1 : 0);
        if (total > 0) {
          setPendingPackConflict({
            filePath,
            conflicts,
            customStatConflicts,
            presetConflicts,
            aliasConflicts,
            sizingBucketsConflict,
          });
          return;
        }
        await executeImportPack(filePath, 'rename');
        return;
      }
      await executeImportPack(filePath, popupConflictPref);
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка импорта пакета', 'Failed to import config pack')
      );
    } finally {
      setBusyImport(false);
    }
  };

  const handleSaveSizing = async (overridePostflop?: number[], overridePreflop?: number[]) => {
    const postEdges = overridePostflop ?? parsedPostflop;
    const preEdges = overridePreflop ?? parsedPreflop;
    if (postEdges.length === 0 || preEdges.length === 0) {
      onNotify(
        'bad',
        tr('Укажите хотя бы одну положительную границу сайзинга', 'Enter at least one positive sizing boundary')
      );
      return;
    }
    setSavingSizing(true);
    try {
      const payload: SizingBucketsConfig = {
        postflop_pot_edges: postEdges,
        preflop_bb_edges: preEdges,
      };
      const updated = await api.saveSettings({ sizing_buckets: payload });
      if (updated.sizing_buckets) {
        setPostflopDraft(updated.sizing_buckets.postflop_pot_edges.join(', '));
        setPreflopDraft(updated.sizing_buckets.preflop_bb_edges.join(', '));
      }
      onSizingChanged?.();
      onNotify(
        'good',
        tr('Границы сайзингов сохранены (действуют сразу в инспекторе)', 'Sizing buckets saved (live in Stat Inspector)')
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка сохранения сайзингов', 'Failed to save sizing buckets')
      );
    } finally {
      setSavingSizing(false);
    }
  };

  const handlePickH2nDir = async () => {
    try {
      const res = await api.pickFolder({
        title: tr('Выбрать папку Hand2Note 3 Config', 'Select Hand2Note 3 Config Folder'),
        initial_dir: h2nDraft.trim() || undefined,
      });
      if (!res.cancelled && res.path) {
        const picked = cleanPath(res.path);
        setH2nDraft(picked);
        onChangeH2nConfigPath(picked);
        setH2nConnected(true);
        onNotify('good', tr('Папка Hand2Note 3 Config подключена', 'Hand2Note 3 Config folder connected'));
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка выбора папки', 'Folder picker error'));
    }
  };

  const handleSaveH2nDir = () => {
    const trimmed = h2nDraft.trim();
    onChangeH2nConfigPath(trimmed);
    setH2nConnected(Boolean(trimmed));
    onNotify(
      'good',
      trimmed
        ? tr('Путь к Hand2Note 3 Config сохранён', 'Hand2Note 3 Config path saved')
        : tr('Папка Hand2Note 3 Config отключена', 'Hand2Note 3 Config disconnected')
    );
  };

  const handleDisconnectH2n = () => {
    setH2nDraft('');
    setH2nConnected(false);
    onChangeH2nConfigPath('');
    onNotify(
      'info',
      tr('Папка Hand2Note 3 Config отключена', 'Hand2Note 3 Config disconnected')
    );
  };

  const handleCreateStarter = async () => {
    setBusyStarter(true);
    try {
      const created = await api.createStarterPopup();
      await refreshData();
      onPopupsChanged?.(created.popup_id);
      onNotify(
        'good',
        tr(`Создан стартовый попап «${created.name}»`, `Created starter popup "${created.name}"`)
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось создать стартовый попап', 'Failed to create starter popup')
      );
    } finally {
      setBusyStarter(false);
    }
  };

  const handleDeletePopup = (p: PopupSummaryDto) => {
    setPendingDelete({ kind: 'popup', item: p });
  };

  const togglePopupSel = (pid: number) => {
    setSelectedPopupIds((prev) => {
      const next = new Set(prev);
      if (next.has(pid)) next.delete(pid);
      else next.add(pid);
      return next;
    });
  };

  const togglePresetSel = (pid: number) => {
    setSelectedPresetIds((prev) => {
      const next = new Set(prev);
      if (next.has(pid)) next.delete(pid);
      else next.add(pid);
      return next;
    });
  };

  const toggleDeletePopupSel = (pid: number) => {
    setDeletePopupIds((prev) => {
      const next = new Set(prev);
      if (next.has(pid)) next.delete(pid);
      else next.add(pid);
      return next;
    });
  };

  const toggleDeletePresetSel = (pid: number) => {
    setDeletePresetIds((prev) => {
      const next = new Set(prev);
      if (next.has(pid)) next.delete(pid);
      else next.add(pid);
      return next;
    });
  };

  const toggleDeleteCustomStatSel = (sid: string) => {
    setDeleteCustomStatIds((prev) => {
      const next = new Set(prev);
      if (next.has(sid)) next.delete(sid);
      else next.add(sid);
      return next;
    });
  };

  const filteredPopupsList = useMemo(() => {
    const q = popupSearch.trim().toLowerCase();
    if (!q) return popups;
    return popups.filter((p) => {
      const nm = cleanText(p.name).toLowerCase();
      return nm.includes(q) || String(p.popup_id).includes(q) || (p.source || '').toLowerCase().includes(q);
    });
  }, [popups, popupSearch]);

  const filteredPresetsList = useMemo(() => {
    const q = presetSearch.trim().toLowerCase();
    if (!q) return presets;
    return presets.filter((pr) =>
      `${pr.name} ${pr.kind} ${pr.description || ''} ${pr.script_path || ''}`.toLowerCase().includes(q)
    );
  }, [presets, presetSearch]);

  const filteredCustomStatsList = useMemo(() => {
    const q = customStatSearch.trim().toLowerCase();
    if (!q) return customStats;
    return customStats.filter((st) =>
      `${st.stat_id} ${st.name || ''} ${st.group || ''} ${st.kind}`.toLowerCase().includes(q)
    );
  }, [customStats, customStatSearch]);

  const visibleDeletePopupIds = useMemo(
    () => filteredPopupsList.filter((p) => deletePopupIds.has(p.popup_id)).map((p) => p.popup_id),
    [filteredPopupsList, deletePopupIds]
  );

  const visibleDeletePresetIds = useMemo(
    () => filteredPresetsList.filter((pr) => deletePresetIds.has(pr.preset_id)).map((pr) => pr.preset_id),
    [filteredPresetsList, deletePresetIds]
  );

  const visibleDeleteCustomStatIds = useMemo(
    () => filteredCustomStatsList.filter((st) => deleteCustomStatIds.has(st.stat_id)).map((st) => st.stat_id),
    [filteredCustomStatsList, deleteCustomStatIds]
  );

  const enterDeleteMode = (section: 'popups' | 'presets' | 'custom_stats') => {
    setDeletePopupIds(new Set());
    setDeletePresetIds(new Set());
    setDeleteCustomStatIds(new Set());
    setDeleteModeSection((prev) => (prev === section ? null : section));
  };

  const clearCachedPopupIdIfDeleted = (deletedIds: number[]) => {
    try {
      const cur = Number(window.localStorage.getItem('h2n5:last-popup-id') ?? '');
      if (Number.isFinite(cur) && deletedIds.includes(cur)) {
        window.localStorage.removeItem('h2n5:last-popup-id');
      }
    } catch {
      // ignore storage errors
    }
  };

  const handleDeletePreset = (pr: ResearchPresetDto) => {
    setPendingDelete({ kind: 'preset', item: pr });
  };

  const handleDeleteCustomStat = (st: CustomStatDto) => {
    setPendingDelete({ kind: 'custom_stat', item: st });
  };

  const executePendingDelete = async () => {
    if (!pendingDelete) return;
    const target = pendingDelete;
    setDeletingItem(true);
    try {
      if (target.kind === 'popup') {
        await api.deletePopup(target.item.popup_id);
        clearCachedPopupIdIfDeleted([target.item.popup_id]);
        setSelectedPopupIds((prev) => {
          const next = new Set(prev);
          next.delete(target.item.popup_id);
          return next;
        });
        await refreshData(true);
        onPopupsChanged?.();
        onNotify(
          'info',
          tr(`Попап «${cleanText(target.item.name)}» удалён`, `Deleted popup "${cleanText(target.item.name)}"`)
        );
      } else if (target.kind === 'preset') {
        await api.deleteResearchPreset(target.item.preset_id);
        setSelectedPresetIds((prev) => {
          const next = new Set(prev);
          next.delete(target.item.preset_id);
          return next;
        });
        await refreshData(true);
        onPresetsChanged?.();
        onNotify('info', tr(`Шаблон «${target.item.name}» удалён`, `Deleted template "${target.item.name}"`));
      } else if (target.kind === 'custom_stat') {
        await api.deleteCustomStat(target.item.stat_id);
        setDeleteCustomStatIds((prev) => {
          const next = new Set(prev);
          next.delete(target.item.stat_id);
          return next;
        });
        await refreshData(true);
        onCatalogChanged?.();
        onNotify('info', tr(`Стат «${target.item.stat_id}» удалён`, `Deleted stat "${target.item.stat_id}"`));
      } else if (target.kind === 'popups_batch') {
        const deletedIds: number[] = [];
        try {
          for (const id of target.ids) {
            await api.deletePopup(id);
            deletedIds.push(id);
          }
          onNotify('info', tr(`Удалено попапов: ${deletedIds.length}`, `Deleted ${deletedIds.length} popups`));
          setDeleteModeSection(null);
        } finally {
          if (deletedIds.length > 0) {
            clearCachedPopupIdIfDeleted(deletedIds);
            setSelectedPopupIds((prev) => {
              const next = new Set(prev);
              deletedIds.forEach((id) => next.delete(id));
              return next;
            });
            setDeletePopupIds((prev) => {
              const next = new Set(prev);
              deletedIds.forEach((id) => next.delete(id));
              return next;
            });
            await refreshData(true);
            onPopupsChanged?.();
          }
        }
      } else if (target.kind === 'presets_batch') {
        const deletedIds: number[] = [];
        try {
          for (const id of target.ids) {
            await api.deleteResearchPreset(id);
            deletedIds.push(id);
          }
          onNotify('info', tr(`Удалено шаблонов: ${deletedIds.length}`, `Deleted ${deletedIds.length} templates`));
          setDeleteModeSection(null);
        } finally {
          if (deletedIds.length > 0) {
            setSelectedPresetIds((prev) => {
              const next = new Set(prev);
              deletedIds.forEach((id) => next.delete(id));
              return next;
            });
            setDeletePresetIds((prev) => {
              const next = new Set(prev);
              deletedIds.forEach((id) => next.delete(id));
              return next;
            });
            await refreshData(true);
            onPresetsChanged?.();
          }
        }
      } else {
        const deletedIds: string[] = [];
        try {
          for (const id of target.ids) {
            await api.deleteCustomStat(id);
            deletedIds.push(id);
          }
          onNotify('info', tr(`Удалено статов: ${deletedIds.length}`, `Deleted ${deletedIds.length} custom stats`));
          setDeleteModeSection(null);
        } finally {
          if (deletedIds.length > 0) {
            setDeleteCustomStatIds((prev) => {
              const next = new Set(prev);
              deletedIds.forEach((id) => next.delete(id));
              return next;
            });
            await refreshData(true);
            onCatalogChanged?.();
          }
        }
      }
      setPendingDelete(null);
    } catch (err: unknown) {
      const fallback =
        target.kind === 'popup' || target.kind === 'popups_batch'
          ? tr('Ошибка удаления попапа', 'Failed to delete popup')
          : target.kind === 'preset' || target.kind === 'presets_batch'
            ? tr('Ошибка удаления шаблона', 'Failed to delete template')
            : tr('Ошибка удаления стата', 'Failed to delete stat');
      onNotify('bad', err instanceof Error ? err.message : fallback);
    } finally {
      setDeletingItem(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="wide"
      title={tr('Настройки и перенос конфигов', 'Settings & Config Packs')}
      footer={
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', width: '100%', gap: 10 }}>
          <span className="faint mono" style={{ fontSize: 11.5 }}>
            {appVersion ? `Bulochka-h5 · v${appVersion}` : 'Bulochka-h5'}
          </span>
          <button type="button" className="pd-btn sm gold" onClick={onClose}>
            {tr('Готово', 'Done')}
          </button>
        </div>
      }
    >
      <div style={{ display: 'grid', gap: 14 }}>
        {/* 1. Interface Theme & Language */}
        <section className="sb-street-card" style={{ gap: 12 }}>
          <div style={{ display: 'grid', gap: 8 }}>
            <b style={{ fontSize: 13.5 }}>{tr('Тема оформления', 'Theme')}</b>
            <div className="theme-picker-grid" role="group" aria-label={tr('Тема оформления', 'Theme')}>
              {(
                [
                  {
                    id: 'dark' as UiTheme,
                    label: tr('Тёмная', 'Dark'),
                    bg: '#111315',
                    panel: '#1d2126',
                    accent: '#e8b873',
                    hero: '#3ddc84',
                    bar: '#35383a',
                  },
                  {
                    id: 'light' as UiTheme,
                    label: tr('Светлая', 'Light'),
                    bg: '#efede8',
                    panel: '#ffffff',
                    accent: '#b86f12',
                    hero: '#15803d',
                    bar: '#cdc8bc',
                  },
                  {
                    id: 'neon' as UiTheme,
                    label: 'Neon',
                    title: 'Neon',
                    bg: '#070a14',
                    panel: '#121a34',
                    accent: '#00e5ff',
                    hero: '#a855f7',
                    bar: '#2b3966',
                  },
                  {
                    id: 'aqua' as UiTheme,
                    label: 'Aqua Splash',
                    title: 'Aqua Splash — PANTONE 14-4812',
                    bg: '#0c1417',
                    panel: '#18272c',
                    accent: '#85ced1',
                    hero: '#4ce0a6',
                    bar: '#2a434b',
                  },
                ] as readonly {
                  id: UiTheme;
                  label: string;
                  title?: string;
                  bg: string;
                  panel: string;
                  accent: string;
                  hero: string;
                  bar: string;
                }[]
              ).map((t) => {
                const active = theme === t.id;
                return (
                  <button
                    key={t.id}
                    type="button"
                    className="theme-card"
                    data-testid={`theme-card-${t.id}`}
                    title={t.title ?? t.label}
                    aria-pressed={active}
                    onClick={() => setTheme(t.id)}
                  >
                    <div
                      className="theme-card-preview"
                      style={{
                        background: t.bg,
                        boxShadow:
                          t.id === 'neon'
                            ? 'inset 0 0 0 1px rgba(0, 229, 255, 0.35), 0 0 10px rgba(0, 229, 255, 0.14)'
                            : t.id === 'aqua'
                            ? 'inset 0 0 0 1px rgba(133, 206, 209, 0.35), 0 0 10px rgba(133, 206, 209, 0.14)'
                            : undefined,
                      }}
                    >
                      <div className="theme-card-preview-top">
                        <span className="theme-card-bar" style={{ background: t.bar }} />
                        <span
                          className="theme-card-dot"
                          style={{
                            background: t.accent,
                            boxShadow:
                              t.id === 'neon'
                                ? '0 0 8px #00e5ff'
                                : t.id === 'aqua'
                                ? '0 0 8px #85ced1'
                                : undefined,
                          }}
                        />
                      </div>
                      <div className="theme-card-preview-rows">
                        <span className="theme-card-pill" style={{ background: t.panel }} />
                        <span className="theme-card-pill" style={{ background: t.accent, opacity: 0.85 }} />
                        <span className="theme-card-pill" style={{ background: t.hero, opacity: 0.8 }} />
                      </div>
                    </div>
                    <div className="theme-card-foot">
                      <span className="theme-card-name">{t.label}</span>
                      {active ? (
                        <span className="theme-card-check" aria-hidden="true">
                          <Check size={11} strokeWidth={3} />
                        </span>
                      ) : null}
                    </div>
                  </button>
                );
              })}
            </div>
          </div>

          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
              flexWrap: 'wrap',
              paddingTop: 10,
              borderTop: '1px solid var(--line)',
            }}
          >
            <b style={{ fontSize: 13.5 }}>{tr('Язык интерфейса', 'Interface Language')}</b>
            <div className="pd-seg" role="group" aria-label={tr('Язык', 'Language')}>
              <button type="button" aria-pressed={lang === 'ru'} onClick={() => setLang('ru')}>
                Русский (RU)
              </button>
              <button type="button" aria-pressed={lang === 'en'} onClick={() => setLang('en')}>
                English (EN)
              </button>
            </div>
          </div>

          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
              flexWrap: 'wrap',
              paddingTop: 10,
              borderTop: '1px solid var(--line)',
            }}
          >
            <b style={{ fontSize: 13.5 }}>
              {tr('Знаки после запятой в попапах', 'Popup Decimal Places')}
            </b>
            <div
              className="pd-seg"
              role="group"
              aria-label={tr('Знаки после запятой в попапах', 'Popup Decimal Places')}
            >
              <button
                type="button"
                data-testid="settings-popup-decimals-0"
                aria-pressed={popupDecimals === 0}
                onClick={() => {
                  setPopupDecimalsState(0);
                  writeStoredPopupDecimals(0);
                }}
              >
                {tr('0 (целые · 46)', '0 (whole · 46)')}
              </button>
              <button
                type="button"
                data-testid="settings-popup-decimals-1"
                aria-pressed={popupDecimals === 1}
                onClick={() => {
                  setPopupDecimalsState(1);
                  writeStoredPopupDecimals(1);
                }}
              >
                {tr('1 (десятые · 45.6)', '1 (tenths · 45.6)')}
              </button>
            </div>
          </div>

          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
              flexWrap: 'wrap',
              paddingTop: 10,
              borderTop: '1px solid var(--line)',
            }}
          >
            <div style={{ display: 'grid', gap: 2 }}>
              <b style={{ fontSize: 13.5 }}>{tr('Масштаб интерфейса', 'Interface Scale')}</b>
              <span className="faint" style={{ fontSize: 11.5 }}>
                {tr('Ctrl + колесо или Ctrl + +/−/0 во всех окнах', 'Ctrl + wheel or Ctrl + +/−/0 across windows')}
              </span>
            </div>
            <div
              style={{
                display: 'inline-flex',
                alignItems: 'center',
                gap: 6,
                flexWrap: 'wrap',
                maxWidth: '100%',
              }}
            >
              <button
                type="button"
                className="pd-btn xs"
                data-testid="settings-app-zoom-dec"
                disabled={appZoom <= 0.505}
                title={tr('Уменьшить на 5% (Ctrl −)', 'Zoom out 5% (Ctrl −)')}
                aria-label={tr('Уменьшить масштаб интерфейса', 'Decrease interface scale')}
                onClick={() => void stepAppZoom(-0.05)}
              >
                −
              </button>
              <div
                className="pd-seg"
                role="group"
                aria-label={tr('Масштаб интерфейса', 'Interface Scale')}
              >
                {APP_ZOOM_PRESETS.map((preset) => {
                  const pct = Math.round(preset * 100);
                  const active = Math.abs(appZoom - preset) < 0.005;
                  return (
                    <button
                      key={pct}
                      type="button"
                      data-testid={`settings-app-zoom-${pct}`}
                      aria-pressed={active}
                      onClick={() => void setAppZoom(preset)}
                    >
                      {pct}%
                    </button>
                  );
                })}
              </div>
              <button
                type="button"
                className="pd-btn xs"
                data-testid="settings-app-zoom-inc"
                disabled={appZoom >= 1.995}
                title={tr('Увеличить на 5% (Ctrl +)', 'Zoom in 5% (Ctrl +)')}
                aria-label={tr('Увеличить масштаб интерфейса', 'Increase interface scale')}
                onClick={() => void stepAppZoom(0.05)}
              >
                +
              </button>
              <button
                type="button"
                className="pd-badge"
                data-testid="settings-app-zoom-value"
                title={
                  Math.abs(appZoom - 1.0) >= 0.005
                    ? tr('Сбросить масштаб до 100% (Ctrl 0)', 'Reset interface scale to 100% (Ctrl 0)')
                    : tr('Текущий масштаб', 'Current scale')
                }
                style={{
                  minWidth: 48,
                  justifyContent: 'center',
                  cursor: Math.abs(appZoom - 1.0) >= 0.005 ? 'pointer' : 'default',
                  border: '1px solid var(--line)',
                  background: 'var(--panel-2)',
                  color: Math.abs(appZoom - 1.0) >= 0.005 ? 'var(--accent)' : 'var(--dim)',
                }}
                onClick={() => {
                  if (Math.abs(appZoom - 1.0) >= 0.005) {
                    void setAppZoom(1.0);
                  }
                }}
              >
                {Math.round(appZoom * 100)}%
              </button>
            </div>
          </div>
        </section>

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

        {/* 2. Portable Config Pack Export / Import */}
        <section className="sb-street-card" style={{ gap: 10 }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
            <div>
              <b style={{ fontSize: 13.5 }}>
                {tr('Экспорт и импорт конфигов', 'Config Pack Export & Import')}
              </b>
              <div className="faint" style={{ fontSize: 12 }}>
                {tr(
                  'Бэкап и перенос настроек в один файл.',
                  'Back up or transfer settings in one file.'
                )}
              </div>
            </div>
            <div style={{ display: 'inline-flex', gap: 6 }}>
              <button
                type="button"
                className="pd-btn sm gold"
                disabled={
                  busyExport ||
                  (selectedPopupIds.size === 0 &&
                    !incCustomStats &&
                    !(incResearchPresets && selectedPresetIds.size > 0) &&
                    !(incAliases && aliases.length > 0) &&
                    !incSizing)
                }
                onClick={() => void handleExportPack()}
              >
                <Download size={13} />
                {busyExport ? tr('Экспорт...', 'Exporting...') : tr('Экспорт в файл…', 'Export to File…')}
              </button>
              <button
                type="button"
                className="pd-btn sm"
                disabled={busyImport}
                onClick={() => void handleImportPack()}
              >
                <Upload size={13} />
                {busyImport ? tr('Импорт...', 'Importing...') : tr('Импорт из файла…', 'Import from File…')}
              </button>
            </div>
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 14, fontSize: 12.5, color: 'var(--dim)' }}>
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
              <input
                type="checkbox"
                checked={incAliases}
                onChange={(e) => setIncAliases(e.target.checked)}
              />
              {tr(`Алиасы (${aliases.length})`, `Aliases (${aliases.length})`)}
            </label>
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
              <input
                type="checkbox"
                checked={incCustomStats}
                onChange={(e) => setIncCustomStats(e.target.checked)}
              />
              {tr(`Кастомные статы (${customStats.length})`, `Custom stats (${customStats.length})`)}
            </label>
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
              <input
                type="checkbox"
                checked={incResearchPresets}
                onChange={(e) => setIncResearchPresets(e.target.checked)}
              />
              {tr(`Шаблоны ресерчей (${selectedPresetIds.size}/${presets.length})`, `Research templates (${selectedPresetIds.size}/${presets.length})`)}
            </label>
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
              <input
                type="checkbox"
                checked={incSizing}
                onChange={(e) => setIncSizing(e.target.checked)}
              />
              {tr('Настройки бетсайзингов', 'Bet-sizing buckets')}
            </label>
            {popups.length > 0 ? (
              <span className="faint">
                {tr(
                  `Попапов: ${selectedPopupIds.size} из ${popups.length}`,
                  `Popups: ${selectedPopupIds.size} of ${popups.length}`
                )}
              </span>
            ) : null}
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8, fontSize: 12.5 }}>
            <label htmlFor="settings-popup-conflict-policy" className="dim">
              {tr('При совпадении имён попапов:', 'On popup name conflict:')}
            </label>
            <PdSelect
              id="settings-popup-conflict-policy"
              size="sm"
              style={{ width: 'auto', minWidth: 210 }}
              ariaLabel={tr('При совпадении имён попапов', 'On popup name conflict')}
              value={popupConflictPref}
              options={[
                { value: 'ask', label: tr('Спрашивать при совпадении', 'Ask on conflict') },
                { value: 'rename', label: tr('Создать копии с суффиксом (2)', 'Keep both — suffix (2)') },
                { value: 'overwrite', label: tr('Обновить существующие', 'Overwrite existing') },
                { value: 'skip', label: tr('Пропустить совпавшие', 'Skip existing') },
              ]}
              onChange={(val) => {
                const next = val as 'ask' | PopupConflictPolicy;
                setPopupConflictPref(next);
                setUiPref('h2n5:popup-import-conflict-policy', next);
              }}
            />
          </div>

          {/* Installed Popups Management List */}
          <div style={{ display: 'grid', gap: 6 }}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
              <span className="dim" style={{ fontSize: 12, fontWeight: 650 }}>
                {tr(`Установленные попапы (${popups.length})`, `Installed Popups (${popups.length})`)}
              </span>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                {popups.length >= 2 ? (
                  <button
                    type="button"
                    className={`pd-btn xs ${deleteModeSection === 'popups' ? 'danger' : 'ghost'}`}
                    data-testid="settings-popups-batch-del-mode"
                    onClick={() => enterDeleteMode('popups')}
                  >
                    <Trash2 size={11} />
                    {deleteModeSection === 'popups'
                      ? tr('Готово', 'Done')
                      : tr('Удалить списком', 'Batch delete')}
                  </button>
                ) : null}
                <button
                  type="button"
                  className="pd-btn xs"
                  disabled={busyStarter}
                  onClick={() => void handleCreateStarter()}
                >
                  <Sparkles size={12} />
                  {busyStarter
                    ? tr('Создание...', 'Creating...')
                    : tr('Установить базовый демо-шаблон (48 статов)', 'Install Basic Demo (48 stats)')}
                </button>
              </div>
            </div>
            {popups.length === 0 ? (
              <div className="faint" style={{ fontSize: 12, padding: '6px 0' }}>
                {tr(
                  'Попапов пока нет. Импортируйте .pdpack.json, H2N3 Config, скачайте из Каталога или поставьте базовый демо-шаблон (48 статов).',
                  'No popups yet. Import .pdpack.json, H2N3 Config, browse Catalog, or install the Basic Demo (48 stats).'
                )}
              </div>
            ) : (() => {
              const isDelMode = deleteModeSection === 'popups';
              const activeSet = isDelMode ? deletePopupIds : selectedPopupIds;
              return (
              <>
                <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 6 }}>
                  <div style={{ position: 'relative', flex: '1 1 160px', display: 'flex', alignItems: 'center' }}>
                    <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                    <input
                      className="pd-input xs"
                      data-testid="settings-popups-search"
                      style={{ width: '100%', paddingLeft: 24, height: 26 }}
                      value={popupSearch}
                      onChange={(e) => setPopupSearch(e.target.value)}
                      placeholder={tr('Поиск попапов…', 'Search popups…')}
                    />
                  </div>
                  <button
                    type="button"
                    className="pd-btn xs ghost"
                    disabled={filteredPopupsList.length === 0}
                    onClick={() =>
                      (isDelMode ? setDeletePopupIds : setSelectedPopupIds)((prev) => {
                        const next = new Set(prev);
                        filteredPopupsList.forEach((p) => next.add(p.popup_id));
                        return next;
                      })
                    }
                  >
                    {tr('Выбрать все', 'Select all')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost"
                    disabled={activeSet.size === 0}
                    onClick={() => (isDelMode ? setDeletePopupIds : setSelectedPopupIds)(new Set())}
                  >
                    {tr('Снять выбор', 'Clear')}
                  </button>
                  {isDelMode && visibleDeletePopupIds.length > 0 ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost-danger"
                      data-testid="settings-popups-batch-delete-btn"
                      onClick={() =>
                        setPendingDelete({
                          kind: 'popups_batch',
                          ids: visibleDeletePopupIds,
                        })
                      }
                    >
                      <Trash2 size={11} />
                      {tr(`Удалить (${visibleDeletePopupIds.length})`, `Delete (${visibleDeletePopupIds.length})`)}
                    </button>
                  ) : null}
                </div>
                <div style={{ display: 'grid', gap: 4, maxHeight: 165, overflowY: 'auto' }}>
                  {(() => {
                    const nameCounts = new Map<string, number>();
                    for (const item of popups) {
                      const key = cleanText(item.name).trim().toLowerCase();
                      nameCounts.set(key, (nameCounts.get(key) ?? 0) + 1);
                    }
                    if (filteredPopupsList.length === 0) {
                      return (
                        <div className="faint" style={{ fontSize: 12, padding: '4px 0' }}>
                          {tr('Совпадений не найдено.', 'No matching popups.')}
                        </div>
                      );
                    }
                    return filteredPopupsList.map((p) => {
                      const checked = activeSet.has(p.popup_id);
                      const popupLabel = cleanText(p.name);
                      const isDupName = (nameCounts.get(cleanText(p.name).trim().toLowerCase()) ?? 0) > 1;
                      return (
                        <div
                          key={p.popup_id}
                          style={{
                            display: 'flex',
                            alignItems: 'center',
                            gap: 8,
                            padding: '5px 8px',
                            borderRadius: 7,
                            background: 'var(--panel)',
                            border: isDelMode && checked ? '1px solid var(--a-allin)' : '1px solid var(--line)',
                          }}
                        >
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => (isDelMode ? toggleDeletePopupSel : togglePopupSel)(p.popup_id)}
                            aria-label={cleanText(p.name)}
                          />
                          <b style={{ fontSize: 12.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {cleanText(p.name)}
                          </b>
                          {isDupName ? (
                            <span className="faint mono" style={{ fontSize: 11 }}>
                              #{p.popup_id}
                            </span>
                          ) : null}
                          <span className="pd-badge" style={{ fontSize: 10 }}>
                            {p.page_count} {tr('вкл.', 'tabs')}
                          </span>
                          <span className="faint" style={{ fontSize: 11 }}>{p.source}</span>
                          <div style={{ marginLeft: 'auto', display: 'inline-flex', gap: 4 }}>
                            <button
                              type="button"
                              className="pd-btn xs ghost icon-only"
                              disabled={busyExport}
                              title={tr('Экспортировать только этот попап', 'Export only this popup')}
                              onClick={() => void handleExportPack([p.popup_id], popupLabel)}
                            >
                              <Download size={12} />
                            </button>
                            <button
                              type="button"
                              className="pd-btn xs ghost-danger icon-only"
                              title={tr('Удалить попап', 'Delete popup')}
                              onClick={() => handleDeletePopup(p)}
                            >
                              <Trash2 size={12} />
                            </button>
                          </div>
                        </div>
                      );
                    });
                  })()}
                </div>
              </>
              );
            })()}
          </div>

          {/* Global Research Templates Management List */}
          <div style={{ display: 'grid', gap: 6, paddingTop: 4, borderTop: '1px solid var(--line)' }}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
              <span className="dim" style={{ fontSize: 12, fontWeight: 650 }}>
                {tr(`Шаблоны ресерчей (${presets.length})`, `Research Templates (${presets.length})`)}
              </span>
              {presets.length >= 2 ? (
                <button
                  type="button"
                  className={`pd-btn xs ${deleteModeSection === 'presets' ? 'danger' : 'ghost'}`}
                  data-testid="settings-presets-batch-del-mode"
                  onClick={() => enterDeleteMode('presets')}
                >
                  <Trash2 size={11} />
                  {deleteModeSection === 'presets'
                    ? tr('Готово', 'Done')
                    : tr('Удалить списком', 'Batch delete')}
                </button>
              ) : null}
            </div>
            {presets.length === 0 ? (
              <div className="faint" style={{ fontSize: 12, padding: '2px 0' }}>
                {tr(
                  'Шаблонов пока нет — добавляйте Python-скрипты и наборы статов матрицы во вкладке «Ресерчи».',
                  'No research templates yet — save Python scripts or Compare Matrix stat sets in the "Research" tab.'
                )}
              </div>
            ) : (() => {
              const isDelMode = deleteModeSection === 'presets';
              const activeSet = isDelMode ? deletePresetIds : selectedPresetIds;
              return (
              <>
                <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 6 }}>
                  <div style={{ position: 'relative', flex: '1 1 160px', display: 'flex', alignItems: 'center' }}>
                    <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                    <input
                      className="pd-input xs"
                      data-testid="settings-presets-search"
                      style={{ width: '100%', paddingLeft: 24, height: 26 }}
                      value={presetSearch}
                      onChange={(e) => setPresetSearch(e.target.value)}
                      placeholder={tr('Поиск шаблонов…', 'Search templates…')}
                    />
                  </div>
                  <button
                    type="button"
                    className="pd-btn xs ghost"
                    disabled={filteredPresetsList.length === 0}
                    onClick={() =>
                      (isDelMode ? setDeletePresetIds : setSelectedPresetIds)((prev) => {
                        const next = new Set(prev);
                        filteredPresetsList.forEach((pr) => next.add(pr.preset_id));
                        return next;
                      })
                    }
                  >
                    {tr('Выбрать все', 'Select all')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost"
                    disabled={activeSet.size === 0}
                    onClick={() => (isDelMode ? setDeletePresetIds : setSelectedPresetIds)(new Set())}
                  >
                    {tr('Снять выбор', 'Clear')}
                  </button>
                  {isDelMode && visibleDeletePresetIds.length > 0 ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost-danger"
                      data-testid="settings-presets-batch-delete-btn"
                      onClick={() =>
                        setPendingDelete({
                          kind: 'presets_batch',
                          ids: visibleDeletePresetIds,
                        })
                      }
                    >
                      <Trash2 size={11} />
                      {tr(`Удалить (${visibleDeletePresetIds.length})`, `Delete (${visibleDeletePresetIds.length})`)}
                    </button>
                  ) : null}
                </div>
                <div style={{ display: 'grid', gap: 4, maxHeight: 150, overflowY: 'auto' }}>
                  {filteredPresetsList.length === 0 ? (
                    <div className="faint" style={{ fontSize: 12, padding: '4px 0' }}>
                      {tr('Совпадений не найдено.', 'No matching templates.')}
                    </div>
                  ) : (
                    filteredPresetsList.map((pr) => {
                      const checked = activeSet.has(pr.preset_id);
                      const isMatrix = pr.kind === 'compare_matrix';
                      const isPots = pr.kind === 'pots_report';
                      const safeFile = cleanText(pr.name);
                      return (
                        <div
                          key={pr.preset_id}
                          style={{
                            display: 'flex',
                            alignItems: 'center',
                            gap: 8,
                            padding: '5px 8px',
                            borderRadius: 7,
                            background: 'var(--panel)',
                            border: isDelMode && checked ? '1px solid var(--a-allin)' : '1px solid var(--line)',
                          }}
                        >
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => (isDelMode ? toggleDeletePresetSel : togglePresetSel)(pr.preset_id)}
                            aria-label={pr.name}
                          />
                          <b style={{ fontSize: 12.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {pr.name}
                          </b>
                          <span className={`pd-badge ${isMatrix ? 'blue' : isPots ? 'green' : 'gold'}`} style={{ fontSize: 10 }}>
                            {isMatrix ? tr('Матрица', 'Matrix') : isPots ? tr('Банки и позиции', 'Pots & Positions') : 'Python'}
                          </span>
                          <span className="faint mono" style={{ fontSize: 11, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {isMatrix
                              ? `${Array.isArray(pr.params?.stats) ? pr.params.stats.length : 0} ${tr('стат.', 'stats')}`
                              : isPots
                                ? pr.description || tr('Шаблон фильтров', 'Filter preset')
                                : pr.has_embedded_code
                                  ? tr('код встроен', 'embedded')
                                  : fileBasename(pr.script_path)}
                          </span>
                          <div style={{ marginLeft: 'auto', display: 'inline-flex', gap: 4 }}>
                            <button
                              type="button"
                              className="pd-btn xs ghost icon-only"
                              disabled={busyExport}
                              title={tr('Экспортировать только этот шаблон', 'Export only this template')}
                              onClick={() => void handleExportPack(undefined, safeFile, [pr.preset_id])}
                            >
                              <Download size={12} />
                            </button>
                            <button
                              type="button"
                              className="pd-btn xs ghost-danger icon-only"
                              title={tr('Удалить шаблон', 'Delete template')}
                              onClick={() => handleDeletePreset(pr)}
                            >
                              <Trash2 size={12} />
                            </button>
                          </div>
                        </div>
                      );
                    })
                  )}
                </div>
              </>
              );
            })()}
          </div>

          {/* Custom Stats Management List */}
          {customStats.length > 0 ? (() => {
            const isDelMode = deleteModeSection === 'custom_stats';
            return (
            <div style={{ display: 'grid', gap: 6, paddingTop: 4, borderTop: '1px solid var(--line)' }}>
              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                <span className="dim" style={{ fontSize: 12, fontWeight: 650 }}>
                  {tr(`Кастомные статы (${customStats.length})`, `Custom Stats (${customStats.length})`)}
                </span>
                {customStats.length >= 2 ? (
                  <button
                    type="button"
                    className={`pd-btn xs ${isDelMode ? 'danger' : 'ghost'}`}
                    data-testid="settings-custom-stats-batch-del-mode"
                    onClick={() => enterDeleteMode('custom_stats')}
                  >
                    <Trash2 size={11} />
                    {isDelMode ? tr('Готово', 'Done') : tr('Удалить списком', 'Batch delete')}
                  </button>
                ) : null}
              </div>
              <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 6 }}>
                <div style={{ position: 'relative', flex: '1 1 160px', display: 'flex', alignItems: 'center' }}>
                  <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                  <input
                    className="pd-input xs"
                    data-testid="settings-custom-stats-search"
                    style={{ width: '100%', paddingLeft: 24, height: 26 }}
                    value={customStatSearch}
                    onChange={(e) => setCustomStatSearch(e.target.value)}
                    placeholder={tr('Поиск статов…', 'Search stats…')}
                  />
                </div>
                {isDelMode ? (
                  <>
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      disabled={filteredCustomStatsList.length === 0}
                      onClick={() =>
                        setDeleteCustomStatIds((prev) => {
                          const next = new Set(prev);
                          filteredCustomStatsList.forEach((st) => next.add(st.stat_id));
                          return next;
                        })
                      }
                    >
                      {tr('Выбрать все', 'Select all')}
                    </button>
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      disabled={deleteCustomStatIds.size === 0}
                      onClick={() => setDeleteCustomStatIds(new Set())}
                    >
                      {tr('Снять выбор', 'Clear')}
                    </button>
                    {visibleDeleteCustomStatIds.length > 0 ? (
                      <button
                        type="button"
                        className="pd-btn xs ghost-danger"
                        data-testid="settings-custom-stats-batch-delete-btn"
                        onClick={() =>
                          setPendingDelete({
                            kind: 'custom_stats_batch',
                            ids: visibleDeleteCustomStatIds,
                          })
                        }
                      >
                        <Trash2 size={11} />
                        {tr(`Удалить (${visibleDeleteCustomStatIds.length})`, `Delete (${visibleDeleteCustomStatIds.length})`)}
                      </button>
                    ) : null}
                  </>
                ) : null}
              </div>
              <div style={{ display: 'grid', gap: 4, maxHeight: 130, overflowY: 'auto' }}>
                {filteredCustomStatsList.length === 0 ? (
                  <div className="faint" style={{ fontSize: 12, padding: '4px 0' }}>
                    {tr('Совпадений не найдено.', 'No matching custom stats.')}
                  </div>
                ) : (
                  filteredCustomStatsList.map((st) => {
                    const checked = isDelMode && deleteCustomStatIds.has(st.stat_id);
                    return (
                    <div
                      key={st.stat_id}
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        gap: 8,
                        padding: '5px 8px',
                        borderRadius: 7,
                        background: 'var(--panel)',
                        border: checked ? '1px solid var(--a-allin)' : '1px solid var(--line)',
                      }}
                    >
                      {isDelMode ? (
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() => toggleDeleteCustomStatSel(st.stat_id)}
                          aria-label={st.stat_id}
                        />
                      ) : null}
                      <b className="mono" style={{ fontSize: 12 }}>{st.stat_id}</b>
                      {st.name && st.name !== st.stat_id ? (
                        <span className="dim" style={{ fontSize: 12, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {st.name}
                        </span>
                      ) : null}
                      <span className="pd-badge" style={{ fontSize: 10 }}>{st.kind}</span>
                      <button
                        type="button"
                        className="pd-btn xs ghost-danger icon-only"
                        style={{ marginLeft: 'auto' }}
                        title={tr('Удалить стат', 'Delete stat')}
                        onClick={() => handleDeleteCustomStat(st)}
                      >
                        <Trash2 size={12} />
                      </button>
                    </div>
                    );
                  })
                )}
              </div>
            </div>
            );
          })() : null}
        </section>

        {/* 3. Editable Bet-Sizing Buckets */}
        <section className="sb-street-card" style={{ gap: 10 }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
            <div>
              <b style={{ fontSize: 13.5 }}>
                {tr('Интервалы бетсайзинга', 'Bet-Sizing Buckets')}
              </b>
              <div className="faint" style={{ fontSize: 12 }}>
                {tr('Границы через запятую.', 'Comma-separated upper bounds.')}
              </div>
            </div>
            <div style={{ display: 'inline-flex', gap: 6 }}>
              <button
                type="button"
                className="pd-btn xs ghost"
                disabled={savingSizing}
                onClick={() => {
                  setPostflopDraft(DEFAULT_POSTFLOP_EDGES.join(', '));
                  setPreflopDraft(DEFAULT_PREFLOP_BB_EDGES.join(', '));
                  void handleSaveSizing(DEFAULT_POSTFLOP_EDGES, DEFAULT_PREFLOP_BB_EDGES);
                }}
              >
                <RotateCcw size={12} />
                {tr('По умолчанию', 'Reset Default')}
              </button>
              <button
                type="button"
                className="pd-btn xs gold"
                disabled={savingSizing}
                onClick={() => void handleSaveSizing()}
              >
                <Save size={12} />
                {savingSizing ? tr('Сохранение...', 'Saving...') : tr('Сохранить сайзинги', 'Save Sizing')}
              </button>
            </div>
          </div>

          <div className="db-create-grid" style={{ alignItems: 'start' }}>
            <div className="form-row">
              <label htmlFor="sizing-postflop-edges">
                {tr('Постфлоп (% от банка)', 'Postflop (% of pot)')}
              </label>
              <input
                id="sizing-postflop-edges"
                className="pd-input mono"
                style={{ fontSize: 12.5 }}
                value={postflopDraft}
                onChange={(e) => setPostflopDraft(e.target.value)}
                placeholder="25, 40, 60, 90, 110, 175"
              />
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                {postflopPreview.map((lbl) => (
                  <span key={lbl} className="pd-badge" style={{ fontSize: 10.5 }}>
                    {lbl}
                  </span>
                ))}
              </div>
            </div>

            <div className="form-row">
              <label htmlFor="sizing-preflop-edges">
                {tr('Префлоп (в bb)', 'Preflop (in bb)')}
              </label>
              <input
                id="sizing-preflop-edges"
                className="pd-input mono"
                style={{ fontSize: 12.5 }}
                value={preflopDraft}
                onChange={(e) => setPreflopDraft(e.target.value)}
                placeholder="2, 2.5, 3, 4, 5, 7"
              />
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                {preflopPreview.map((lbl) => (
                  <span key={lbl} className="pd-badge" style={{ fontSize: 10.5 }}>
                    {lbl}
                  </span>
                ))}
              </div>
            </div>
          </div>
        </section>

        {/* 4. Optional Hand2Note 3 Config Folder Connection + Clean Disconnect */}
        <section className="sb-street-card" style={{ gap: 8 }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
              <b style={{ fontSize: 13.5 }}>
                {tr('Папка Hand2Note 3 Config', 'Hand2Note 3 Config Folder')}
              </b>
              <span className={`pd-badge ${h2nConnected ? 'green' : ''}`} style={{ fontSize: 10.5 }}>
                {h2nConnected ? tr('Подключено', 'Connected') : tr('Не подключено', 'Not connected')}
              </span>
            </div>
            {h2nConnected ? (
              <button
                type="button"
                className="pd-btn xs ghost-danger"
                onClick={handleDisconnectH2n}
                title={tr('Отключить папку Hand2Note 3 Config', 'Disconnect Hand2Note 3 Config folder')}
              >
                <Unplug size={12} />
                {tr('Отключить', 'Disconnect')}
              </button>
            ) : null}
          </div>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <input
              id="settings-h2n-cfg"
              className="pd-input mono"
              style={{ flex: '1 1 220px', minWidth: 0, fontSize: 12.5 }}
              value={h2nDraft}
              onChange={(e) => setH2nDraft(e.target.value)}
              placeholder={tr('Не задана', 'Not set')}
            />
            <button
              type="button"
              className="pd-btn sm"
              onClick={() => void handlePickH2nDir()}
            >
              <FolderOpen size={13} />
              {tr('Папка…', 'Browse…')}
            </button>
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={h2nDraft.trim() === h2nConfigPath.trim()}
              onClick={handleSaveH2nDir}
            >
              <Save size={13} />
              {tr('Сохранить', 'Save')}
            </button>
          </div>
          <span className="faint" style={{ fontSize: 12 }}>
            {tr(
              'Для импорта попапов и алиасов из Hand2Note 3.',
              'For importing popups and aliases from Hand2Note 3.'
            )}
          </span>
        </section>
      </div>

      <PopupConflictModal
        open={pendingPackConflict != null}
        conflicts={pendingPackConflict?.conflicts ?? []}
        customStatConflicts={pendingPackConflict?.customStatConflicts ?? []}
        presetConflicts={pendingPackConflict?.presetConflicts ?? []}
        aliasConflicts={pendingPackConflict?.aliasConflicts ?? []}
        sizingBucketsConflict={pendingPackConflict?.sizingBucketsConflict ?? false}
        busy={busyImport}
        onChoose={(policy) => {
          if (pendingPackConflict) {
            void executeImportPack(pendingPackConflict.filePath, policy);
          }
        }}
        onCancel={() => setPendingPackConflict(null)}
      />

      <Modal
        open={pendingDelete !== null}
        onClose={() => {
          if (!deletingItem) setPendingDelete(null);
        }}
        title={
          pendingDelete?.kind === 'popup'
            ? tr('Удалить попап?', 'Delete Popup?')
            : pendingDelete?.kind === 'popups_batch'
              ? tr('Удалить выбранные попапы?', 'Delete Selected Popups?')
              : pendingDelete?.kind === 'preset'
                ? tr('Удалить шаблон ресерча?', 'Delete Research Template?')
                : pendingDelete?.kind === 'presets_batch'
                  ? tr('Удалить выбранные шаблоны?', 'Delete Selected Templates?')
                  : pendingDelete?.kind === 'custom_stats_batch'
                    ? tr('Удалить выбранные статы?', 'Delete Selected Custom Stats?')
                    : tr('Удалить кастомный стат?', 'Delete Custom Stat?')
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn ghost"
              disabled={deletingItem}
              onClick={() => setPendingDelete(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn danger"
              disabled={deletingItem}
              onClick={() => void executePendingDelete()}
            >
              {deletingItem ? tr('Удаляю…', 'Deleting…') : tr('Удалить', 'Delete')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {pendingDelete?.kind === 'popup'
            ? tr(
                `Удалить попап «${cleanText(pendingDelete.item.name)}»? Это действие нельзя отменить.`,
                `Delete popup "${cleanText(pendingDelete.item.name)}"? This cannot be undone.`
              )
            : pendingDelete?.kind === 'popups_batch'
              ? tr(
                  `Удалить выбранные попапы (${pendingDelete.ids.length} шт.)? Это действие нельзя отменить.`,
                  `Delete ${pendingDelete.ids.length} selected popups? This cannot be undone.`
                )
              : pendingDelete?.kind === 'preset'
                ? tr(
                    `Удалить шаблон ресерча «${pendingDelete.item.name}»? Это действие нельзя отменить.`,
                    `Delete research template "${pendingDelete.item.name}"? This cannot be undone.`
                  )
                : pendingDelete?.kind === 'presets_batch'
                  ? tr(
                      `Удалить выбранные шаблоны (${pendingDelete.ids.length} шт.)? Это действие нельзя отменить.`,
                      `Delete ${pendingDelete.ids.length} selected research templates? This cannot be undone.`
                    )
                  : pendingDelete?.kind === 'custom_stat'
                    ? tr(
                        `Удалить кастомный стат «${pendingDelete.item.stat_id}»? Это действие нельзя отменить.`,
                        `Delete custom stat "${pendingDelete.item.stat_id}"? This cannot be undone.`
                      )
                    : pendingDelete?.kind === 'custom_stats_batch'
                      ? tr(
                          `Удалить выбранные кастомные статы (${pendingDelete.ids.length} шт.)? Это действие нельзя отменить.`,
                          `Delete ${pendingDelete.ids.length} selected custom stats? This cannot be undone.`
                        )
                      : null}
        </p>
      </Modal>
    </Modal>
  );
};
