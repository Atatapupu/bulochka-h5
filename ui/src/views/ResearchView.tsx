import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  BookmarkPlus,
  BookOpen,
  ChevronDown,
  ChevronRight,
  Copy,
  Download,
  ExternalLink,
  FolderInput,
  FolderOpen,
  FolderPlus,
  GitCompare,
  Layers,
  PanelLeftClose,
  PanelLeftOpen,
  Play,
  RefreshCw,
  Search,
  ShieldAlert,
  Sparkles,
  Star,
  Terminal,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import { api, ApiError } from '../api/client';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../config/edition';
import type {
  BulochkaStatusDto,
  FilterSpec,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  OpenHandFn,
  ResearchFolderScope,
  ResearchPresetCodeResponse,
  ResearchPresetDto,
  ResearchRunDetail,
  ResearchRunSummary,
  ScriptRunResponse,
  StatCatalogItem,
  SubjectSpec,
} from '../api/types';
import {
  cleanPath,
  fileBasename,
  fmtDateCompact,
} from '../utils/format';
import { buildBulochkaPackFilename } from '../utils/packFilename';
import { PdSelect } from '../components/PdSelect';
import { Modal } from '../components/Modal';
import { ErrorBoundary } from '../components/ErrorBoundary';
import { BulochkaVychitkaPanel } from '../components/bulochka/BulochkaVychitkaPanel';
import { ResearchCompareMatrix } from '../components/research/ResearchCompareMatrix';
import { PotsReportPanel } from '../components/research/PotsReportPanel';
import { SpinReportPanel } from '../components/research/SpinReportPanel';
import { ResearchFolderTree } from '../components/research/ResearchFolderTree';
import { ReportCanvas, ReportDisplayToggles } from '../components/research/ReportCanvas';
import { useI18n } from '../i18n';
import { FieldScreeningPanel, PlayerSimilarityPanel } from './AntiFraudView';

type ResearchInnerTab = 'scripts' | 'pots' | 'spins' | 'compare' | 'antifraud' | 'vychitka';
type AntiFraudSubTab = 'screening' | 'similarity';

const AGENT_GUIDE_REL_PATH = 'docs/AGENT-RESEARCH-AND-STATS-GUIDE.md';

interface ResearchViewProps {
  visible?: boolean;
  subjectReady?: boolean;
  hasActiveDb?: boolean;
  dbKey: string;
  dbIdentity?: string;
  totalHands?: number;
  agentGuidePath?: string | null;
  presetsRev?: number;
  subjectsRev?: number;
  sizingRev?: number;
  catalog?: StatCatalogItem[];
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  isSpinScope?: boolean;
  bulochkaStatus?: BulochkaStatusDto | null;
  pendingInnerTab?: ResearchInnerTab | null;
  onConsumedPendingInnerTab?: () => void;
  pendingVychitkaHands?: number[] | null;
  pendingVychitkaLabel?: string | null;
  onClearPendingVychitka?: () => void;
  pendingStudySetId?: string | null;
  pendingVychitkaMode?: 'mistakes' | 'study' | null;
  onConsumedPendingStudySet?: () => void;
  onSendHandsToVychitka?: (handUids: number[], spotLabel: string) => void;
  onOpenStudySet?: (setId: string, mode: 'study_all' | 'mistakes') => void;
  onBulochkaChanged?: () => void;
  onOpenSettings?: () => void;
  onOpenExport?: (preset: import('../api/types').ExportModalPreset) => void;
  onOpenGraph?: () => void;
  onOpenStarterSpinPopup?: () => Promise<void> | void;
  onOpenHand: OpenHandFn;
  starredMap?: Map<number, HandBookmarkDto>;
  starredFolders?: HandBookmarkFolderDto[];
  onToggleStar?: (handUid: number, targetPlayerId?: number | null) => Promise<void> | void;
  onAssignStarFolder?: (
    handUid: number,
    folderId: number | null,
    targetPlayerId?: number | null
  ) => Promise<void> | void;
  onPresetsChanged?: () => void;
  onSubjectsChanged?: () => Promise<void>;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function kindLabel(kind: string, lang: 'ru' | 'en'): string {
  const en = lang === 'en';
  switch (kind) {
    case 'dashboard':
      return en ? 'Dashboard' : 'Дашборд';
    case 'distribution':
      return en ? 'Distribution' : 'Распределение';
    case 'spot_map':
      return en ? 'Spot Map' : 'Карта спотов';
    case 'subjects_compare':
      return en ? 'Compare' : 'Сравнение';
    case 'table':
      return en ? 'Table' : 'Таблица';
    case 'range_13x13':
      return en ? 'Range 13×13' : 'Диапазон 13×13';
    case 'antifraud_run':
      return en ? 'Screening' : 'Скрининг';
    case 'antifraud_similarity':
      return en ? 'Clones & Links' : 'Клоны и связи';
    case 'spin_report':
      return en ? 'Spins cEV' : 'Спины cEV';
    case 'pots_report':
      return en ? 'Pots & Stacks' : 'Банки и стеки';
    default:
      return kind;
  }
}

function canOpenDetailInTab(kind: string): boolean {
  return (
    kind === 'subjects_compare' ||
    kind === 'pots_report' ||
    kind === 'spin_report' ||
    kind === 'antifraud_run' ||
    kind === 'antifraud_similarity'
  );
}

export const ResearchView: React.FC<ResearchViewProps> = ({
  visible = true,
  subjectReady = true,
  hasActiveDb,
  dbKey,
  dbIdentity,
  totalHands = 0,
  agentGuidePath = null,
  presetsRev = 0,
  subjectsRev = 0,
  sizingRev = 0,
  catalog,
  subject,
  subjectLabel,
  filter,
  isSpinScope = false,
  bulochkaStatus = null,
  pendingInnerTab = null,
  onConsumedPendingInnerTab,
  pendingVychitkaHands = null,
  pendingVychitkaLabel = null,
  onClearPendingVychitka,
  pendingStudySetId = null,
  pendingVychitkaMode = null,
  onConsumedPendingStudySet,
  onSendHandsToVychitka,
  onOpenStudySet,
  onBulochkaChanged,
  onOpenSettings,
  onOpenExport,
  onOpenGraph,
  onOpenStarterSpinPopup,
  onOpenHand,
  starredMap,
  starredFolders = [],
  onToggleStar,
  onAssignStarFolder,
  onPresetsChanged,
  onSubjectsChanged,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const trRef = useRef(tr);
  trRef.current = tr;
  const loadRunsSeqRef = useRef(0);
  const [innerTab, setInnerTab] = useState<ResearchInnerTab>(isSpinScope ? 'spins' : 'scripts');
  const [potsMounted, setPotsMounted] = useState(false);
  const [spinsMounted, setSpinsMounted] = useState(isSpinScope);
  const prevSpinScopeRef = useRef(isSpinScope);
  const [loadedPotsPreset, setLoadedPotsPreset] = useState<{
    id: number;
    name: string;
    params: Record<string, unknown>;
  } | null>(null);
  const [antiFraudSubTab, setAntiFraudSubTab] = useState<AntiFraudSubTab>('screening');
  const [antiFraudMounted, setAntiFraudMounted] = useState(false);
  const [screeningMounted, setScreeningMounted] = useState(true);
  const [similarityMounted, setSimilarityMounted] = useState(false);
  const [vychitkaMounted, setVychitkaMounted] = useState(false);

  const [loadedCompareRun, setLoadedCompareRun] = useState<ResearchRunDetail | null>(null);
  const [loadedPotsRun, setLoadedPotsRun] = useState<ResearchRunDetail | null>(null);
  const [loadedSpinRun, setLoadedSpinRun] = useState<ResearchRunDetail | null>(null);
  const [loadedScreeningRun, setLoadedScreeningRun] = useState<ResearchRunDetail | null>(null);
  const [loadedSimilarityRun, setLoadedSimilarityRun] = useState<ResearchRunDetail | null>(null);

  useEffect(() => {
    if (!IS_OFFLINE_BUILD && !isOfflineEdition() && innerTab === 'vychitka' && !vychitkaMounted) {
      setVychitkaMounted(true);
    }
    if (innerTab === 'pots' && !potsMounted) {
      setPotsMounted(true);
    }
    if (innerTab === 'spins' && !spinsMounted) {
      setSpinsMounted(true);
    }
    if (innerTab === 'antifraud' && !antiFraudMounted) {
      setAntiFraudMounted(true);
    }
  }, [innerTab, vychitkaMounted, potsMounted, spinsMounted, antiFraudMounted]);

  useEffect(() => {
    if (!antiFraudMounted) return;
    if (antiFraudSubTab === 'screening' && !screeningMounted) {
      setScreeningMounted(true);
    }
    if (antiFraudSubTab === 'similarity' && !similarityMounted) {
      setSimilarityMounted(true);
    }
  }, [antiFraudMounted, antiFraudSubTab, screeningMounted, similarityMounted]);

  useEffect(() => {
    if (!prevSpinScopeRef.current && isSpinScope && !pendingInnerTab) {
      setSpinsMounted(true);
      setInnerTab('spins');
    }
    prevSpinScopeRef.current = isSpinScope;
  }, [isSpinScope, pendingInnerTab]);

  useEffect(() => {
    if (pendingInnerTab) {
      if (pendingInnerTab === 'vychitka' && (IS_OFFLINE_BUILD || isOfflineEdition())) {
        onConsumedPendingInnerTab?.();
        return;
      }
      setInnerTab(pendingInnerTab);
      if (pendingInnerTab === 'vychitka') {
        setVychitkaMounted(true);
      }
      if (pendingInnerTab === 'pots') {
        setPotsMounted(true);
      }
      if (pendingInnerTab === 'spins') {
        setSpinsMounted(true);
      }
      if (pendingInnerTab === 'antifraud') {
        setAntiFraudMounted(true);
      }
      onConsumedPendingInnerTab?.();
    }
  }, [pendingInnerTab, onConsumedPendingInnerTab]);
  const [simSeedPlayerId, setSimSeedPlayerId] = useState<number | null>(null);
  const [simSeedPlayerName, setSimSeedPlayerName] = useState<string | null>(null);

  // Global Research Templates (shared across ALL databases in config.sqlite) + nested folders
  const [scriptPresets, setScriptPresets] = useState<ResearchPresetDto[]>([]);
  const [presetFolders, setPresetFolders] = useState<string[]>([]);
  const [runningPresetId, setRunningPresetId] = useState<number | null>(null);
  const [presetName, setPresetName] = useState('');
  const [scriptFolder, setScriptFolder] = useState('');
  const [saveAsPreset, setSaveAsPreset] = useState(true);
  const [savingPreset, setSavingPreset] = useState(false);

  // Per-DB Saved Reports state (live inside active <db>.pddb/meta.sqlite) + nested folders
  const [runs, setRuns] = useState<ResearchRunSummary[]>([]);
  const [runFolders, setRunFolders] = useState<string[]>([]);
  const [currentDbSig, setCurrentDbSig] = useState<string>('');
  const [currentDbUuid, setCurrentDbUuid] = useState<string>('');
  const [runsDbUuid, setRunsDbUuid] = useState<string>('');
  const [runsDbKey, setRunsDbKey] = useState<string>('');
  const [selectedRunId, setSelectedRunId] = useState<number | null>(null);
  const [detail, setDetail] = useState<ResearchRunDetail | null>(null);
  const [kindFilter, setKindFilter] = useState<string>('');
  const [sidebarSearch, setSidebarSearch] = useState<string>('');
  const [hubSearch, setHubSearch] = useState<string>('');
  const [confirmDialog, setConfirmDialog] = useState<{
    title: string;
    message: string;
    confirmLabel: string;
    onConfirm: () => Promise<void>;
  } | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);
  const [showFractions, setShowFractions] = useState(false);
  const [showDeltas, setShowDeltas] = useState(false);
  const [savedCompareTransposed, setSavedCompareTransposed] = useState(false);
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [runsSectionCollapsed, setRunsSectionCollapsed] = useState(false);
  const [presetsSectionCollapsed, setPresetsSectionCollapsed] = useState(false);
  const [refreshingRuns, setRefreshingRuns] = useState(false);
  const lastAutoRefreshRef = useRef<number>(0);
  const prevVisibleRef = useRef<boolean>(visible);
  const prevInnerTabRef = useRef<ResearchInnerTab>(innerTab);

  // Folder modals (Create / Subfolder / Rename) and Move-Item modal
  const [folderModal, setFolderModal] = useState<
    | { mode: 'create'; scope: ResearchFolderScope; parentPath: string }
    | { mode: 'rename'; scope: ResearchFolderScope; oldPath: string }
    | null
  >(null);
  const [folderInput, setFolderInput] = useState('');
  const [moveModal, setMoveModal] = useState<{
    scope: ResearchFolderScope;
    id: number;
    title: string;
    currentFolder: string;
  } | null>(null);
  const [moveTargetFolder, setMoveTargetFolder] = useState('');
  const [folderBusy, setFolderBusy] = useState(false);
  const [scriptApprovalModal, setScriptApprovalModal] = useState<{
    preset: ResearchPresetDto;
    codeInfo: ResearchPresetCodeResponse;
  } | null>(null);
  const [loadingScriptApproval, setLoadingScriptApproval] = useState(false);
  const importReportInputRef = useRef<HTMLInputElement | null>(null);

  const [runnerOpen, setRunnerOpen] = useState(false);
  const [guideOpen, setGuideOpen] = useState(false);
  const [scriptPath, setScriptPath] = useState('');
  const [scriptArgs, setScriptArgs] = useState('');
  const [running, setRunning] = useState(false);
  const [runningLabel, setRunningLabel] = useState<string>('');
  const [runningElapsedSec, setRunningElapsedSec] = useState<number>(0);
  const [scriptResult, setScriptResult] = useState<ScriptRunResponse | null>(null);
  const scriptAbortRef = useRef<AbortController | null>(null);

  const isAnyScriptRunning = running || runningPresetId != null;

  const handleCancelScript = useCallback(() => {
    scriptAbortRef.current?.abort();
    scriptAbortRef.current = null;
    setRunning(false);
    setRunningPresetId(null);
    setRunningLabel('');
  }, []);

  useEffect(() => {
    return () => {
      scriptAbortRef.current?.abort();
      scriptAbortRef.current = null;
    };
  }, []);

  useEffect(() => {
    if (!isAnyScriptRunning) {
      setRunningElapsedSec(0);
      return;
    }
    const started = Date.now();
    setRunningElapsedSec(0);
    const id = window.setInterval(() => {
      setRunningElapsedSec(Math.floor((Date.now() - started) / 1000));
    }, 500);
    return () => window.clearInterval(id);
  }, [isAnyScriptRunning]);

  const loadScriptPresets = useCallback(async () => {
    try {
      const res = await api.listResearchPresets();
      // Show Python scripts & saved Pots Report templates in the sidebar (Compare Matrix presets live in the Compare tab)
      setScriptPresets(res.presets.filter((p) => p.kind === 'script' || p.kind === 'pots_report'));
      setPresetFolders(res.folders ?? []);
    } catch {
      // ignore transient error
    }
  }, []);

  useEffect(() => {
    void loadScriptPresets();
  }, [presetsRev, loadScriptPresets]);

  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:]*$/, '') : '');
  const dbActive = hasActiveDb ?? Boolean(stableDb && !stableDb.startsWith('none'));

  const loadRuns = useCallback(
    async (selectId?: number) => {
      const targetDbKey = stableDb;
      const seq = ++loadRunsSeqRef.current;
      if (!dbActive) {
        setRuns([]);
        setRunFolders([]);
        setCurrentDbSig('');
        setCurrentDbUuid('');
        setRunsDbUuid('');
        setRunsDbKey(targetDbKey);
        setSelectedRunId(null);
        setDetail(null);
        return;
      }
      try {
        const res = await api.listResearch({ limit: 200 });
        for (let page = 1; page < 50 && res.runs.length === page * 200; page++) {
          const more = await api.listResearch({ limit: 200, offset: page * 200 });
          res.runs.push(...more.runs);
          if (more.runs.length < 200) break;
        }
        if (loadRunsSeqRef.current !== seq) return;
        setRuns(res.runs);
        setRunFolders(res.folders ?? []);
        setCurrentDbSig(res.current_db_snapshot_sig ?? '');
        setCurrentDbUuid(res.current_db_uuid ?? '');
        setRunsDbUuid(res.current_db_uuid ?? '');
        setRunsDbKey(targetDbKey);
        if (selectId != null) {
          setSelectedRunId(selectId);
        } else if (res.runs.length > 0) {
          setSelectedRunId((prev) =>
            prev != null && res.runs.some((r) => r.run_id === prev) ? prev : res.runs[0].run_id
          );
        } else {
          setSelectedRunId(null);
          setDetail(null);
        }
      } catch (err: unknown) {
        if (loadRunsSeqRef.current !== seq) return;
        onNotify('bad', err instanceof Error ? err.message : trRef.current('Ошибка загрузки ресерчей', 'Failed to load research runs'));
      }
    },
    [dbActive, stableDb, onNotify]
  );

  const filteredPresets = useMemo(() => {
    const q = sidebarSearch.trim().toLowerCase();
    if (!q) return scriptPresets;
    return scriptPresets.filter((p) => {
      const hay = `${p.name} ${p.script_path ?? ''} ${p.folder ?? ''} ${p.description ?? ''}`.toLowerCase();
      return hay.includes(q);
    });
  }, [scriptPresets, sidebarSearch]);

  const filteredRuns = useMemo(() => {
    const q = sidebarSearch.trim().toLowerCase();
    return runs.filter((r) => {
      if (kindFilter && r.kind !== kindFilter) return false;
      if (!q) return true;
      const hay = `${r.title} ${kindLabel(r.kind, lang)} ${r.folder ?? ''} ${r.script_path ?? ''}`.toLowerCase();
      return hay.includes(q);
    });
  }, [runs, kindFilter, sidebarSearch, lang]);

  const hubFilteredPresets = useMemo(() => {
    const q = hubSearch.trim().toLowerCase();
    if (!q) return scriptPresets;
    return scriptPresets.filter((p) => {
      const hay = `${p.name} ${p.script_path ?? ''} ${p.folder ?? ''} ${p.description ?? ''}`.toLowerCase();
      return hay.includes(q);
    });
  }, [scriptPresets, hubSearch]);

  const newestRuns = useMemo(
    () =>
      [...runs].sort((a, b) =>
        b.created_at !== a.created_at ? b.created_at - a.created_at : b.run_id - a.run_id
      ),
    [runs]
  );

  const findMatchingRunForPreset = useCallback(
    (preset: ResearchPresetDto): ResearchRunSummary | null => {
      if (newestRuns.length === 0 || preset.kind === 'pots_report') return null;
      const pSha = preset.embedded_code_sha256?.trim() ?? '';
      if (pSha) {
        const byHash = newestRuns.find((r) => r.script_hash && r.script_hash === pSha);
        if (byHash) return byHash;
      }
      const normScriptPath = (p?: string | null) =>
        cleanPath(p?.trim()).trim().replace(/\//g, '\\').toLowerCase();
      const pPath = normScriptPath(preset.script_path);
      if (pPath) {
        const byPath = newestRuns.find(
          (r) => r.script_path?.trim() && normScriptPath(r.script_path) === pPath
        );
        if (byPath) return byPath;
      }
      const pTitle = preset.name.trim().toLowerCase();
      if (pTitle) {
        const byTitle = newestRuns.find(
          (r) => !r.script_path?.trim() && r.title.trim().toLowerCase() === pTitle
        );
        if (byTitle) return byTitle;
      }
      return null;
    },
    [newestRuns]
  );

  const openSavedRunFromSidebar = useCallback(
    (run: ResearchRunSummary) => {
      if (kindFilter && run.kind !== kindFilter) {
        setKindFilter('');
      }
      setSelectedRunId(run.run_id);
    },
    [kindFilter]
  );

  const prevDbKeyRef = useRef<string>(dbKey);
  const lastLoadedRunMetaRef = useRef<string>('');

  // Full reset ONLY when active database identity changes (never on auto-import snapshot ticks)
  useEffect(() => {
    scriptAbortRef.current?.abort();
    scriptAbortRef.current = null;
    lastLoadedRunMetaRef.current = '';
    setRunning(false);
    setRunningPresetId(null);
    setRunningLabel('');
    setKindFilter('');
    setRuns([]);
    setCurrentDbSig('');
    setCurrentDbUuid('');
    setRunsDbUuid('');
    setSelectedRunId(null);
    setDetail(null);
    setLoadedCompareRun(null);
    setLoadedPotsRun(null);
    setLoadedSpinRun(null);
    setLoadedScreeningRun(null);
    setLoadedSimilarityRun(null);
    setSimSeedPlayerId(null);
    setSimSeedPlayerName(null);
    void loadRuns();
  }, [stableDb, loadRuns]);

  const handleChildSavedRun = useCallback(
    (runId?: number) => {
      lastAutoRefreshRef.current = Date.now();
      void loadRuns(runId);
    },
    [loadRuns]
  );

  const clearLoadedPotsRun = useCallback(() => setLoadedPotsRun(null), []);
  const clearLoadedSpinRun = useCallback(() => setLoadedSpinRun(null), []);
  const clearLoadedCompareRun = useCallback(() => setLoadedCompareRun(null), []);
  const clearLoadedScreeningRun = useCallback(() => setLoadedScreeningRun(null), []);
  const clearLoadedSimilarityRun = useCallback(() => setLoadedSimilarityRun(null), []);

  const openDetailInTab = useCallback((d: ResearchRunDetail) => {
    if (d.kind === 'subjects_compare') {
      setLoadedCompareRun(d);
      setInnerTab('compare');
    } else if (d.kind === 'pots_report') {
      setLoadedPotsRun(d);
      setPotsMounted(true);
      setInnerTab('pots');
    } else if (d.kind === 'spin_report') {
      setLoadedSpinRun(d);
      setSpinsMounted(true);
      setInnerTab('spins');
    } else if (d.kind === 'antifraud_run') {
      setLoadedScreeningRun(d);
      setAntiFraudMounted(true);
      setScreeningMounted(true);
      setAntiFraudSubTab('screening');
      setInnerTab('antifraud');
    } else if (d.kind === 'antifraud_similarity') {
      setLoadedSimilarityRun(d);
      setAntiFraudMounted(true);
      setSimilarityMounted(true);
      setAntiFraudSubTab('similarity');
      setInnerTab('antifraud');
    }
  }, []);

  // Soft-refresh run list on snapshot bump (auto-import) without killing active scripts or open report
  useEffect(() => {
    if (prevDbKeyRef.current === dbKey) return;
    prevDbKeyRef.current = dbKey;
    if (!dbActive) return;
    void loadRuns();
  }, [dbKey, dbActive, loadRuns]);

  const handleRefreshResearchLists = useCallback(async () => {
    setRefreshingRuns(true);
    lastAutoRefreshRef.current = Date.now();
    try {
      await Promise.all([loadRuns(), loadScriptPresets()]);
    } finally {
      setRefreshingRuns(false);
    }
  }, [loadRuns, loadScriptPresets]);

  useEffect(() => {
    const wasVisible = prevVisibleRef.current;
    const prevTab = prevInnerTabRef.current;
    prevVisibleRef.current = visible;
    prevInnerTabRef.current = innerTab;
    if (!visible || innerTab !== 'scripts') return;
    if ((!wasVisible || prevTab !== 'scripts') && Date.now() - lastAutoRefreshRef.current > 1500) {
      lastAutoRefreshRef.current = Date.now();
      void Promise.all([loadRuns(), loadScriptPresets()]);
    }
  }, [visible, innerTab, loadRuns, loadScriptPresets]);

  useEffect(() => {
    if (!visible || innerTab !== 'scripts') return;
    const onFocus = () => {
      if (Date.now() - lastAutoRefreshRef.current > 1500) {
        lastAutoRefreshRef.current = Date.now();
        void Promise.all([loadRuns(), loadScriptPresets()]);
      }
    };
    window.addEventListener('focus', onFocus);
    return () => window.removeEventListener('focus', onFocus);
  }, [visible, innerTab, loadRuns, loadScriptPresets]);

  useEffect(() => {
    if (filteredRuns.length === 0) {
      if (selectedRunId != null) {
        setSelectedRunId(null);
        setDetail(null);
      }
      return;
    }
    if (selectedRunId == null || !filteredRuns.some((r) => r.run_id === selectedRunId)) {
      setSelectedRunId(filteredRuns[0].run_id);
    }
  }, [filteredRuns, selectedRunId]);

  const selectedRunRow =
    selectedRunId != null ? runs.find((r) => r.run_id === selectedRunId) : undefined;
  const selectedRunMetaKey = selectedRunRow
    ? `${stableDb}|${selectedRunRow.run_id}:${selectedRunRow.created_at}`
    : '';

  useEffect(() => {
    if (selectedRunId == null || runsDbKey !== stableDb || !selectedRunRow) {
      if (selectedRunId == null) {
        lastLoadedRunMetaRef.current = '';
        setDetail(null);
      }
      return;
    }
    if (lastLoadedRunMetaRef.current === selectedRunMetaKey) {
      return;
    }
    let cancelled = false;
    api
      .getResearchRun(selectedRunId, runsDbUuid || currentDbUuid || undefined)
      .then((d) => {
        if (!cancelled) {
          lastLoadedRunMetaRef.current = selectedRunMetaKey;
          setDetail(d);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          onNotify('bad', err instanceof Error ? err.message : trRef.current('Не удалось загрузить запуск', 'Failed to load run'));
        }
      });
    return () => {
      cancelled = true;
    };
  }, [stableDb, runsDbKey, selectedRunId, selectedRunRow, selectedRunMetaKey, onNotify]);

  const handlePickScriptFile = async () => {
    try {
      const res = await api.pickFiles({
        title: tr('Выбрать Python-скрипт ресерча (.py)', 'Select Python Research Script (.py)'),
        multiple: false,
        filters: [{ name: tr('Python скрипты', 'Python scripts'), extensions: ['py'] }],
      });
      if (!res.cancelled && res.paths.length > 0) {
        const picked = cleanPath(res.paths[0]);
        setScriptPath(picked);
        setPresetName((prev) =>
          prev.trim() ? prev : fileBasename(picked).replace(/\.py$/i, '')
        );
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось открыть диалог выбора .py', 'Failed to open .py picker'));
    }
  };

  const handleSaveScriptPreset = async () => {
    const trimmedPath = scriptPath.trim();
    if (!trimmedPath) return;
    const finalName =
      presetName.trim() || fileBasename(trimmedPath).replace(/\.py$/i, '') || 'Python research';
    setSavingPreset(true);
    try {
      const parsedArgs = scriptArgs.trim().split(/\s+/).filter(Boolean);
      const saved = await api.saveResearchPreset({
        name: finalName,
        kind: 'script',
        script_path: trimmedPath,
        params: { args: parsedArgs },
        folder: scriptFolder.trim(),
        embed_script_code: true,
      });
      await loadScriptPresets();
      onPresetsChanged?.();
      onNotify(
        'good',
        tr(
          `Шаблон «${saved.name}» сохранён для всех баз${saved.has_embedded_code ? ' (код встроен)' : ''}`,
          `Template "${saved.name}" saved for all databases${saved.has_embedded_code ? ' (code embedded)' : ''}`
        )
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось сохранить шаблон', 'Failed to save template'));
    } finally {
      setSavingPreset(false);
    }
  };

  const handleRunScript = async () => {
    const trimmedPath = scriptPath.trim();
    if (!trimmedPath) return;
    const autoName =
      presetName.trim() || fileBasename(trimmedPath).replace(/\.py$/i, '') || 'Python research';
    scriptAbortRef.current?.abort();
    const ac = new AbortController();
    scriptAbortRef.current = ac;
    setRunning(true);
    setRunningLabel(autoName);
    setScriptResult(null);
    try {
      const parsedArgs = scriptArgs.trim().split(/\s+/).filter(Boolean);
      const res = await api.runResearchScript(
        {
          script_path: trimmedPath,
          args: parsedArgs,
          timeout_secs: 3600,
          folder: scriptFolder.trim() || undefined,
          save_preset_name: saveAsPreset ? autoName : null,
          save_preset_folder: scriptFolder.trim() || undefined,
        },
        ac.signal
      );
      if (ac.signal.aborted) return;
      setScriptResult(res);
      if (res.saved_preset) {
        await loadScriptPresets();
        onPresetsChanged?.();
      }
      if (res.success) {
        if (res.new_runs.length === 0) {
          onNotify(
            'info',
            tr(
              'Скрипт завершился (код 0), но новых отчётов не сохранил — проверьте вызов main() и db.save_research_run(...)',
              'Script exited 0 but saved 0 new reports — check main() and db.save_research_run(...)'
            )
          );
        } else {
          onNotify(
            'good',
            tr(
              `Скрипт завершён за ${Math.round(res.duration_ms)} мс · новых отчётов: ${res.new_runs.length}`,
              `Script finished in ${Math.round(res.duration_ms)} ms · new reports: ${res.new_runs.length}`
            )
          );
        }
        await loadRuns(res.new_runs[0]?.run_id);
      } else {
        onNotify('bad', tr(`Скрипт завершился с кодом ${res.exit_code}`, `Script exited with code ${res.exit_code}`));
      }
    } catch (err: unknown) {
      if (ac.signal.aborted) return;
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка запуска скрипта', 'Failed to run script'));
    } finally {
      if (scriptAbortRef.current === ac) {
        scriptAbortRef.current = null;
        setRunning(false);
        setRunningLabel('');
      }
    }
  };

  const openScriptApprovalForPreset = async (preset: ResearchPresetDto) => {
    if (loadingScriptApproval) return;
    setLoadingScriptApproval(true);
    try {
      const codeInfo = await api.getResearchPresetCode(preset.preset_id);
      setScriptApprovalModal({ preset, codeInfo });
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось загрузить код скрипта для проверки', 'Failed to load embedded script code for review')
      );
    } finally {
      setLoadingScriptApproval(false);
    }
  };

  const handleRunPreset = async (preset: ResearchPresetDto, approveSha256?: string) => {
    if (preset.kind === 'pots_report') {
      setPotsMounted(true);
      setLoadedPotsPreset({
        id: preset.preset_id,
        name: preset.name,
        params: preset.params ?? {},
      });
      setInnerTab('pots');
      return;
    }
    if (
      !approveSha256 &&
      preset.kind === 'script' &&
      preset.has_embedded_code &&
      preset.embedded_code_trusted === false
    ) {
      await openScriptApprovalForPreset(preset);
      return;
    }
    scriptAbortRef.current?.abort();
    const ac = new AbortController();
    scriptAbortRef.current = ac;
    setRunningPresetId(preset.preset_id);
    setRunningLabel(preset.name);
    setScriptResult(null);
    try {
      const res = await api.runResearchPreset(
        preset.preset_id,
        {
          timeout_secs: 3600,
          ...(approveSha256 ? { approve_script_sha256: approveSha256 } : {}),
        },
        ac.signal
      );
      if (ac.signal.aborted) return;
      if (approveSha256) {
        void loadScriptPresets();
      }
      setScriptResult(res);
      if (res.success) {
        onNotify(
          'good',
          tr(
            `Шаблон «${preset.name}» выполнен за ${Math.round(res.duration_ms)} мс · отчётов: ${res.new_runs.length}`,
            `Template "${preset.name}" finished in ${Math.round(res.duration_ms)} ms · reports: ${res.new_runs.length}`
          )
        );
        await loadRuns(res.new_runs[0]?.run_id);
      } else {
        setRunnerOpen(true);
        onNotify(
          'bad',
          tr(
            `Шаблон «${preset.name}» завершился с кодом ${res.exit_code}`,
            `Template "${preset.name}" exited with code ${res.exit_code}`
          )
        );
      }
    } catch (err: unknown) {
      if (ac.signal.aborted) return;
      if (!approveSha256 && err instanceof ApiError && err.code === 'SCRIPT_APPROVAL_REQUIRED') {
        await openScriptApprovalForPreset(preset);
        return;
      }
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка запуска шаблона', 'Failed to run template'));
    } finally {
      if (scriptAbortRef.current === ac) {
        scriptAbortRef.current = null;
        setRunningPresetId(null);
        setRunningLabel('');
      }
    }
  };

  const handleDeletePreset = (preset: ResearchPresetDto) => {
    setConfirmDialog({
      title: tr('Удалить шаблон?', 'Delete Template?'),
      message: tr(
        `Удалить общий шаблон «${preset.name}»? Это действие нельзя отменить.`,
        `Delete shared template "${preset.name}"? This cannot be undone.`
      ),
      confirmLabel: tr('Удалить', 'Delete'),
      onConfirm: async () => {
        try {
          await api.deleteResearchPreset(preset.preset_id);
          await loadScriptPresets();
          onPresetsChanged?.();
          onNotify('info', tr(`Шаблон «${preset.name}» удалён`, `Template "${preset.name}" deleted`));
        } catch (err: unknown) {
          onNotify('bad', err instanceof Error ? err.message : tr('Ошибка удаления шаблона', 'Failed to delete template'));
        }
      },
    });
  };

  const handlePromoteDetailToPreset = async () => {
    if (!detail || !detail.script_path?.trim()) return;
    setSavingPreset(true);
    try {
      const rawArgs = Array.isArray(detail.params?.args)
        ? detail.params.args.filter((x): x is string => typeof x === 'string')
        : [];
      const saved = await api.saveResearchPreset({
        name: detail.title,
        kind: 'script',
        script_path: detail.script_path,
        params: { args: rawArgs },
        embed_script_code: true,
      });
      await loadScriptPresets();
      onPresetsChanged?.();
      onNotify(
        'good',
        tr(
          `«${saved.name}» добавлен в общие шаблоны (доступен на любой базе)`,
          `"${saved.name}" added to global templates (available in all databases)`
        )
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось сохранить шаблон', 'Failed to save template'));
    } finally {
      setSavingPreset(false);
    }
  };

  const isDetailInPresets = useMemo(() => {
    if (!detail?.script_path?.trim()) return false;
    return scriptPresets.some(
      (p) =>
        p.name === detail.title ||
        (p.script_path.trim() !== '' && p.script_path.trim() === detail.script_path?.trim())
    );
  }, [detail, scriptPresets]);

  const handleDeleteRun = (runId: number, title?: string) => {
    setConfirmDialog({
      title: tr('Удалить отчёт?', 'Delete Report?'),
      message: title
        ? tr(
            `Удалить сохранённый отчёт «${title}»? Это действие нельзя отменить.`,
            `Delete saved report "${title}"? This cannot be undone.`
          )
        : tr(
            `Удалить сохранённый отчёт #${runId}? Это действие нельзя отменить.`,
            `Delete saved report #${runId}? This cannot be undone.`
          ),
      confirmLabel: tr('Удалить', 'Delete'),
      onConfirm: async () => {
        try {
          const expectedUuid = (runsDbUuid || currentDbUuid || '').trim() || undefined;
          await api.deleteResearchRun(runId, expectedUuid);
          onNotify('info', tr(`Отчёт #${runId} удалён`, `Report #${runId} deleted`));
          await loadRuns();
        } catch (err: unknown) {
          onNotify(
            'bad',
            err instanceof ApiError && err.status === 409
              ? tr(
                  'Активная база изменилась — удаление отменено, чтобы не затронуть чужую базу. Обновите список.',
                  'Active database changed — delete aborted to protect the other database. Refresh the list.'
                )
              : err instanceof Error
                ? err.message
                : tr('Ошибка удаления', 'Failed to delete')
          );
        }
      },
    });
  };

  // --- Nested Folders & Subfolders CRUD ---
  const openCreateFolder = (scope: ResearchFolderScope, parentPath: string) => {
    setFolderModal({ mode: 'create', scope, parentPath });
    setFolderInput('');
  };

  const openRenameFolder = (scope: ResearchFolderScope, oldPath: string) => {
    const leaf = oldPath.split('/').pop() ?? oldPath;
    setFolderModal({ mode: 'rename', scope, oldPath });
    setFolderInput(leaf);
  };

  const handleSubmitFolderModal = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!folderModal) return;
    const rawName = folderInput
      .trim()
      .replace(/\\/g, '/')
      .replace(/\/+/g, '/')
      .replace(/^\/+|\/+$/g, '');
    if (!rawName) return;
    setFolderBusy(true);
    try {
      if (folderModal.mode === 'create') {
        const fullPath = folderModal.parentPath ? `${folderModal.parentPath}/${rawName}` : rawName;
        const expectedUuid =
          folderModal.scope === 'runs' || folderModal.scope === 'cohorts'
            ? (runsDbUuid || currentDbUuid || '').trim() || undefined
            : undefined;
        const res = await api.createResearchFolder(folderModal.scope, fullPath, expectedUuid);
        if (folderModal.scope === 'presets') setPresetFolders(res.folders);
        else setRunFolders(res.folders);
        onNotify('good', tr(`Создана папка «${fullPath}»`, `Folder "${fullPath}" created`));
      } else {
        const parent = folderModal.oldPath.includes('/')
          ? folderModal.oldPath.slice(0, folderModal.oldPath.lastIndexOf('/'))
          : '';
        const newPath = rawName.includes('/') ? rawName : parent ? `${parent}/${rawName}` : rawName;
        const expectedUuid =
          folderModal.scope === 'runs' || folderModal.scope === 'cohorts'
            ? (runsDbUuid || currentDbUuid || '').trim() || undefined
            : undefined;
        const res = await api.renameResearchFolder(
          folderModal.scope,
          folderModal.oldPath,
          newPath,
          expectedUuid
        );
        if (folderModal.scope === 'presets') {
          setPresetFolders(res.folders);
          await loadScriptPresets();
        } else {
          setRunFolders(res.folders);
          await loadRuns();
        }
        onNotify('good', tr(`Папка переименована в «${newPath}»`, `Folder renamed to "${newPath}"`));
      }
      setFolderModal(null);
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof ApiError && err.status === 409
          ? tr(
              'Активная база изменилась — переименование папки отменено. Обновите список.',
              'Active database changed — folder rename aborted. Refresh the list.'
            )
          : err instanceof Error
            ? err.message
            : tr('Ошибка операции с папкой', 'Folder action failed')
      );
    } finally {
      setFolderBusy(false);
    }
  };

  const handleDeleteFolder = (scope: ResearchFolderScope, folderPath: string) => {
    setConfirmDialog({
      title: tr('Удалить папку?', 'Delete Folder?'),
      message: tr(
        `Удалить папку «${folderPath}»? Все отчёты и подпапки внутри НЕ удалятся — они поднимутся на уровень выше.`,
        `Delete folder "${folderPath}"? All items and subfolders inside will be kept and moved up one level.`
      ),
      confirmLabel: tr('Удалить папку', 'Delete Folder'),
      onConfirm: async () => {
        try {
          const expectedUuid =
            scope === 'runs' || scope === 'cohorts'
              ? (runsDbUuid || currentDbUuid || '').trim() || undefined
              : undefined;
          const res = await api.deleteResearchFolder(scope, folderPath, expectedUuid);
          if (scope === 'presets') {
            setPresetFolders(res.folders);
            await loadScriptPresets();
          } else {
            setRunFolders(res.folders);
            await loadRuns();
          }
          onNotify('info', tr(`Папка «${folderPath}» удалена`, `Folder "${folderPath}" removed`));
        } catch (err: unknown) {
          onNotify(
            'bad',
            err instanceof ApiError && err.status === 409
              ? tr(
                  'Активная база изменилась — удаление папки отменено. Обновите список.',
                  'Active database changed — folder delete aborted. Refresh the list.'
                )
              : err instanceof Error
                ? err.message
                : tr('Ошибка удаления папки', 'Failed to delete folder')
          );
        }
      },
    });
  };

  const handleMoveItemToFolder = async (
    scope: ResearchFolderScope,
    id: number,
    targetFolder: string
  ) => {
    try {
      if (scope === 'presets') {
        await api.moveResearchPresetFolder(id, targetFolder);
        await loadScriptPresets();
      } else {
        const expectedUuid = (runsDbUuid || currentDbUuid || '').trim() || undefined;
        await api.moveResearchRunFolder(id, targetFolder, expectedUuid);
        await loadRuns();
      }
      onNotify(
        'good',
        targetFolder
          ? tr(`Перемещено в «${targetFolder}»`, `Moved to "${targetFolder}"`)
          : tr('Перемещено в корень', 'Moved to root')
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof ApiError && err.status === 409
          ? tr(
              'Активная база изменилась — перемещение отчёта отменено. Обновите список.',
              'Active database changed — run move aborted. Refresh the list.'
            )
          : err instanceof Error
            ? err.message
            : tr('Ошибка перемещения', 'Move failed')
      );
    }
  };

  const handleConfirmMoveModal = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!moveModal) return;
    setFolderBusy(true);
    try {
      await handleMoveItemToFolder(moveModal.scope, moveModal.id, moveTargetFolder.trim());
      setMoveModal(null);
    } finally {
      setFolderBusy(false);
    }
  };

  // --- Single-Template (.pdpack.json) & Single-Report (.pdreport.json) Export / Import ---
  const triggerJsonDownload = (filename: string, data: unknown) => {
    const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  };

  const handleExportSinglePreset = async (preset: ResearchPresetDto) => {
    try {
      const reqBase = {
        popup_ids: [],
        include_all_popups: false,
        include_custom_stats: false,
        include_sizing_buckets: false,
        include_research_presets: true,
        preset_ids: [preset.preset_id],
        include_aliases: false,
        pack_name: preset.name,
      };
      const previewRes = await api.exportConfigPack({
        ...reqBase,
        output_path: null,
      });
      const contentJson = JSON.stringify(previewRes.pack ?? {}, null, 2);
      const safe = buildBulochkaPackFilename({
        kind: 'Presets',
        label: preset.name,
        contentJson,
      });
      const saveDlg = await api.saveFile({
        title: tr('Экспорт шаблона ресерча (.pdpack.json)', 'Export Research Template (.pdpack.json)'),
        default_name: safe,
        filters: [{ name: 'Bulochka-h5 Pack (.pdpack.json)', extensions: ['json'] }],
      });
      if (saveDlg.cancelled) return;
      const outPath = saveDlg.path ?? null;
      if (outPath) {
        await api.exportConfigPack({
          ...reqBase,
          output_path: outPath,
        });
      } else if (previewRes.pack) {
        triggerJsonDownload(safe, previewRes.pack);
      }
      onNotify('good', tr(`Экспортирован шаблон «${preset.name}»`, `Exported template "${preset.name}"`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка экспорта шаблона', 'Template export failed'));
    }
  };

  const handleExportSingleReport = async (runId: number, title: string) => {
    try {
      const safe = `${title.replace(/[^a-zA-Z0-9а-яА-ЯёЁ _-]+/g, '_').trim() || `report_${runId}`}.pdreport.json`;
      const data = await api.exportResearchRun(runId, runsDbUuid || currentDbUuid || undefined);
      triggerJsonDownload(safe, data);
      onNotify('good', tr(`Экспортирован отчёт «${title}» (.pdreport.json)`, `Exported report "${title}" (.pdreport.json)`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка экспорта отчёта', 'Report export failed'));
    }
  };

  const handleImportReportFile = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    e.target.value = '';
    if (!file) return;
    try {
      const text = await file.text();
      const imported = await api.importResearchRun({ json_text: text });
      await loadRuns(imported.run_id);
      onNotify('good', tr(`Импортирован отчёт «${imported.title}»`, `Imported report "${imported.title}"`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка импорта отчёта', 'Report import failed'));
    }
  };

  const openHandsDirect = (label: string, uids: number[]) => {
    if (uids.length === 0) {
      onNotify('info', tr(`Для «${label}» не привязаны раздачи`, `No hands linked for "${label}"`));
      return;
    }
    onOpenHand(uids[0], uids);
  };

  const displayGuidePath = agentGuidePath?.trim() || AGENT_GUIDE_REL_PATH;

  const copyGuidePath = () => {
    void navigator.clipboard?.writeText(displayGuidePath);
    onNotify('good', tr(`Путь скопирован: ${displayGuidePath}`, `Path copied: ${displayGuidePath}`));
  };

  return (
    <div className="view-pad">
      {/* 4 Purpose-Driven Tabs: Compare Matrix · Reports & Scripts · Field Screening · Clone Finder */}
      <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
        <div className="pd-seg res-tabs-seg" role="tablist" aria-label={tr('Разделы ресерчей', 'Research sections')}>
          <button
            type="button"
            role="tab"
            aria-selected={innerTab === 'scripts'}
            aria-pressed={innerTab === 'scripts'}
            onClick={() => setInnerTab('scripts')}
          >
            {tr('Отчёты и скрипты', 'Reports & Scripts')} ({runs.length})
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={innerTab === 'pots'}
            aria-pressed={innerTab === 'pots'}
            onClick={() => {
              setPotsMounted(true);
              setInnerTab('pots');
            }}
          >
            <Layers size={12} style={{ marginRight: 4, verticalAlign: -1 }} />
            {tr('Банки и позиции', 'Pots & Positions')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={innerTab === 'spins'}
            aria-pressed={innerTab === 'spins'}
            onClick={() => {
              setSpinsMounted(true);
              setInnerTab('spins');
            }}
          >
            {tr('Спины (cEV)', 'Spins (cEV)')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={innerTab === 'compare'}
            aria-pressed={innerTab === 'compare'}
            onClick={() => setInnerTab('compare')}
          >
            {tr('Сравнение', 'Compare')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={innerTab === 'antifraud'}
            aria-pressed={innerTab === 'antifraud'}
            onClick={() => {
              setAntiFraudMounted(true);
              setInnerTab('antifraud');
            }}
          >
            {tr('Антифрод', 'Anti-Fraud')}
          </button>
          {!IS_OFFLINE_BUILD && !isOfflineEdition() ? (
            <button
              type="button"
              role="tab"
              className="res-tab-vychitka"
              aria-selected={innerTab === 'vychitka'}
              aria-pressed={innerTab === 'vychitka'}
              onClick={() => setInnerTab('vychitka')}
            >
              <Sparkles
                size={12}
                style={{
                  marginRight: 4,
                  color: 'currentColor',
                  verticalAlign: -1,
                }}
              />
              {tr('Вычитка', 'Vychitka')}
            </button>
          ) : null}
        </div>

        <button
          type="button"
          className="pd-btn sm ghost"
          style={{ marginLeft: 'auto' }}
          onClick={() => setGuideOpen(true)}
          title={tr('Инструкция для AI-агента: статы, Python-ресерчи, JSON-профили и кастомный антифрод', 'Guide for AI agents: stats, Python scripts, JSON profiles & custom anti-fraud')}
        >
          <BookOpen size={13} />
          {tr('Инструкция для агента', 'Agent Guide')}
        </button>
      </div>

      {/* INNER TAB: Native Customizable Pots, Positions, Stacks & Pot Filters Report */}
      {potsMounted ? (
        <div
          className="pots-tab-slot"
          style={{
            display: innerTab === 'pots' ? 'flex' : 'none',
          }}
        >
          <PotsReportPanel
            visible={visible && innerTab === 'pots'}
            dbKey={dbKey}
            dbIdentity={stableDb}
            subjectReady={subjectReady}
            totalHands={totalHands}
            subject={subject}
            subjectLabel={subjectLabel}
            filter={filter}
            runFolders={runFolders}
            presetFolders={presetFolders}
            loadedPreset={loadedPotsPreset}
            onConsumedLoadedPreset={() => setLoadedPotsPreset(null)}
            loadedRun={loadedPotsRun}
            onConsumedLoadedRun={clearLoadedPotsRun}
            bulochkaStatus={bulochkaStatus}
            onSendHandsToVychitka={onSendHandsToVychitka}
            onOpenExport={onOpenExport}
            onOpenStudySet={onOpenStudySet}
            onOpenHand={onOpenHand}
            starredMap={starredMap}
            starredFolders={starredFolders}
            onToggleStar={onToggleStar}
            onAssignStarFolder={onAssignStarFolder}
            onSavedRun={handleChildSavedRun}
            onSavedPreset={() => {
              void loadScriptPresets();
              onPresetsChanged?.();
            }}
            onNotify={onNotify}
          />
        </div>
      ) : null}

      {/* INNER TAB: Dedicated Spins Analytics (`cEV/game`, 3-way vs HU, Multipliers, $ ROI, Stack Brackets) */}
      {spinsMounted ? (
        <div
          className="pots-tab-slot"
          style={{
            display: innerTab === 'spins' ? 'flex' : 'none',
          }}
        >
          <SpinReportPanel
            visible={visible && innerTab === 'spins'}
            dbKey={dbKey}
            dbIdentity={stableDb}
            subjectReady={subjectReady}
            totalHands={totalHands}
            subject={subject}
            subjectLabel={subjectLabel}
            filter={filter}
            runFolders={runFolders}
            loadedRun={loadedSpinRun}
            onConsumedLoadedRun={clearLoadedSpinRun}
            onSavedRun={handleChildSavedRun}
            onOpenHand={onOpenHand}
            onOpenGraph={onOpenGraph}
            onOpenStarterSpinPopup={onOpenStarterSpinPopup}
            onNotify={onNotify}
          />
        </div>
      ) : null}

      {/* INNER TAB 2: Live Subjects × Stats Comparison (kept mounted so tab switches preserve results) */}
      <div
        className="res-compare-slot"
        style={{
          display: innerTab === 'compare' ? 'flex' : 'none',
          flex: '1 1 0',
          minHeight: 0,
          flexDirection: 'column',
        }}
      >
        <ResearchCompareMatrix
          visible={visible && innerTab === 'compare'}
          dbKey={dbKey}
          dbIdentity={stableDb}
          hasActiveDb={dbActive}
          presetsRev={presetsRev}
          subjectsRev={subjectsRev}
          sizingRev={sizingRev}
          catalog={catalog}
          filter={filter}
          runFolders={runFolders}
          loadedRun={loadedCompareRun}
          onConsumedLoadedRun={clearLoadedCompareRun}
          bulochkaStatus={bulochkaStatus}
          onSendHandsToVychitka={onSendHandsToVychitka}
          onOpenStudySet={onOpenStudySet}
          onOpenHand={onOpenHand}
          onSavedRun={handleChildSavedRun}
          onPresetsChanged={onPresetsChanged}
          onSubjectsChanged={onSubjectsChanged}
          onNotify={onNotify}
        />
      </div>

      {/* INNER TAB 1 (DEFAULT): Global Research Templates + Per-DB Reports */}
      {innerTab === 'scripts' ? (
        <div className={`split-2 res-reports-split ${sidebarCollapsed ? 'sidebar-collapsed' : ''}`}>
          {!sidebarCollapsed ? (
          <aside className="pd-panel scroll-col">
            <div className="pd-panel-head">
              <h2 className="pd-panel-title">{tr('Шаблоны и отчёты', 'Templates & Reports')}</h2>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                <button
                  type="button"
                  className="pd-btn xs ghost icon-only"
                  onClick={() => void handleRefreshResearchLists()}
                  disabled={refreshingRuns}
                  title={tr('Обновить список отчётов и шаблонов', 'Refresh reports and templates')}
                  aria-label={tr('Обновить список отчётов и шаблонов', 'Refresh reports and templates')}
                >
                  <RefreshCw size={12} />
                </button>
                <button
                  type="button"
                  className={`pd-btn xs ${runnerOpen ? 'active' : 'gold'}`}
                  onClick={() => setRunnerOpen((v) => !v)}
                  title={tr('Добавить Python-шаблон или запустить скрипт по активной базе', 'Add Python template or run script on active DB')}
                >
                  <Terminal size={12} />
                  {tr('+ Скрипт', '+ Script')}
                </button>
              </div>
            </div>

            <div className="scroll-body" style={{ padding: 6, display: 'grid', alignContent: 'start', gap: 10 }}>
              <div style={{ position: 'relative', display: 'flex', alignItems: 'center' }}>
                <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                <input
                  className="pd-input xs"
                  data-testid="res-sidebar-search"
                  style={{ width: '100%', paddingLeft: 24, paddingRight: sidebarSearch ? 24 : 8, height: 27, fontSize: 12 }}
                  value={sidebarSearch}
                  onChange={(e) => setSidebarSearch(e.target.value)}
                  placeholder={tr('Поиск шаблонов и отчётов…', 'Search templates & reports…')}
                />
                {sidebarSearch ? (
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    style={{ position: 'absolute', right: 2 }}
                    aria-label={tr('Очистить поиск', 'Clear search')}
                    onClick={() => setSidebarSearch('')}
                  >
                    <X size={11} />
                  </button>
                ) : null}
              </div>
              {(() => {
                const sbQ = sidebarSearch.trim().toLowerCase();
                const pinnedMatches =
                  !sbQ ||
                  tr('Банки, позиции и стеки', 'Pots, Positions & Stacks').toLowerCase().includes(sbQ) ||
                  'pots positions stacks банки позиции стеки'.includes(sbQ);
                const renderPresetsSection = (isFirst: boolean) => (
                  <div
                    className="res-side-section"
                    data-testid="res-presets-section"
                    style={isFirst ? undefined : { borderTop: '1px solid var(--line)', paddingTop: 8 }}
                  >
                    <div className="res-side-head">
                      <button
                        type="button"
                        className="res-side-toggle"
                        data-testid="res-presets-toggle"
                        aria-expanded={!presetsSectionCollapsed}
                        onClick={() => setPresetsSectionCollapsed((v) => !v)}
                      >
                        {presetsSectionCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
                        <span>{tr('Шаблоны', 'Templates')}</span>
                      </button>
                      <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                        <button
                          type="button"
                          className="pd-btn xs ghost icon-only"
                          onClick={() => openCreateFolder('presets', '')}
                          title={tr('Создать папку для шаблонов', 'Create folder for templates')}
                          aria-label={tr('Новая папка шаблонов', 'New template folder')}
                        >
                          <FolderPlus size={12} />
                        </button>
                        <span className="pd-badge" style={{ fontSize: 10 }}>
                          {sbQ
                            ? `${filteredPresets.length + (pinnedMatches ? 1 : 0)}/${scriptPresets.length + 1}`
                            : scriptPresets.length + 1}
                        </span>
                      </div>
                    </div>
                    {!presetsSectionCollapsed ? (
                      <>
                        {/* Pinned built-in system template: always #1 in Global Templates */}
                        {pinnedMatches ? (
                        <div
                          className="preset-item has-run"
                          style={{ borderColor: 'var(--accent-border)' }}
                          onClick={() => {
                            setPotsMounted(true);
                            setInnerTab('pots');
                          }}
                        >
                          <div className="preset-item-top">
                            <button
                              type="button"
                              className="preset-item-title-btn"
                              title={tr('Банки, позиции и стеки', 'Pots, Positions & Stacks')}
                              onClick={(e) => {
                                e.stopPropagation();
                                setPotsMounted(true);
                                setInnerTab('pots');
                              }}
                            >
                              <span className="preset-item-title">
                                {tr('Банки, позиции и стеки', 'Pots, Positions & Stacks')}
                              </span>
                            </button>
                            <button
                              type="button"
                              className="pd-btn xs gold icon-only"
                              style={{ flex: 'none' }}
                              onClick={(e) => {
                                e.stopPropagation();
                                setPotsMounted(true);
                                setInnerTab('pots');
                              }}
                              title={tr('Открыть встроенный отчёт «Банки, позиции и стеки»', 'Open built-in Pots, Positions & Stacks report')}
                              aria-label={tr('Открыть Банки, позиции и стеки', 'Open Pots, Positions & Stacks')}
                            >
                              <Play size={11} />
                            </button>
                          </div>
                          <div className="preset-item-bottom">
                            <div className="preset-item-meta" title={tr('Позиции, стеки, фильтры банков, MTT-входы', 'Positions, stacks, pot filters, MTT entries')}>
                              <span style={{ color: 'var(--accent)' }}>
                                {tr('Позиции, стеки, фильтры банков, MTT-входы', 'Positions, stacks, pot filters, MTT entries')}
                              </span>
                            </div>
                          </div>
                        </div>
                        ) : null}
                        {scriptPresets.length > 0 || presetFolders.length > 0 ? (
                          <ResearchFolderTree
                            scope="presets"
                            folders={presetFolders}
                            items={filteredPresets.map((p) => ({ ...p, id: p.preset_id }))}
                            emptyText={tr(
                              'Добавляйте .py скрипты через «+ Скрипт» или сохраняйте фильтры кнопкой «Шаблон».',
                              'Add .py scripts via "+ Script" or save filter presets via "Template".'
                            )}
                            onCreateSubfolder={(parent) => openCreateFolder('presets', parent)}
                            onRenameFolder={(path) => openRenameFolder('presets', path)}
                            onDeleteFolder={(path) => void handleDeleteFolder('presets', path)}
                            onDropItemToFolder={(id, target) => void handleMoveItemToFolder('presets', id, target)}
                            renderItem={(p) => {
                              const isThisRunning = runningPresetId === p.preset_id;
                              const isPots = p.kind === 'pots_report';
                              const runnable = isPots || p.script_exists || p.has_embedded_code;
                              const matchedRun = findMatchingRunForPreset(p);
                              const isRunActive = Boolean(
                                matchedRun && selectedRunId === matchedRun.run_id && innerTab === 'scripts'
                              );
                              return (
                                <div
                                  className={`preset-item ${matchedRun ? 'has-run' : ''} ${isRunActive ? 'active' : ''}`}
                                  data-testid={`res-preset-item-${p.preset_id}`}
                                  onClick={matchedRun ? () => openSavedRunFromSidebar(matchedRun) : undefined}
                                >
                                  <div className="preset-item-top">
                                    {matchedRun ? (
                                      <button
                                        type="button"
                                        className="preset-item-title-btn"
                                        title={tr(
                                          `${p.name} — нажмите, чтобы открыть сохранённый отчёт`,
                                          `${p.name} — click to view saved report`
                                        )}
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          openSavedRunFromSidebar(matchedRun);
                                        }}
                                      >
                                        <span className="preset-item-title">{p.name}</span>
                                      </button>
                                    ) : (
                                      <div className="preset-item-title" title={p.name}>
                                        {p.name}
                                      </div>
                                    )}
                                    <button
                                      type="button"
                                      className="pd-btn xs gold icon-only"
                                      style={{ flex: 'none' }}
                                      disabled={!runnable || running || runningPresetId != null}
                                      onClick={(e) => {
                                        e.stopPropagation();
                                        void handleRunPreset(p);
                                      }}
                                      title={isPots ? tr('Открыть и запустить отчёт с этими фильтрами', 'Open and run Pots report with this template') : tr('Запустить шаблон по текущей базе', 'Run template on current database')}
                                      aria-label={tr(`Запустить ${p.name}`, `Run ${p.name}`)}
                                    >
                                      <Play size={11} />
                                    </button>
                                  </div>
                                  <div className="preset-item-bottom">
                                    <div className="preset-item-meta" title={p.script_path ? cleanPath(p.script_path) : undefined}>
                                      {isPots ? (
                                        <span style={{ color: 'var(--accent)' }}>{tr('Банки и позиции', 'Pots & Positions')}</span>
                                      ) : (
                                        <>
                                          {p.script_path ? fileBasename(p.script_path) : tr('Встроенный .py', 'Embedded .py')}
                                          {p.has_embedded_code ? (
                                            <span className="preset-embed-tag" title={tr('Код встроен в общий конфиг — работает на любой базе и при экспорте .pdpack.json', 'Source embedded in shared config — runs on any DB & exports via .pdpack.json')}>
                                              · {tr('встроен', 'embedded')}
                                            </span>
                                          ) : !p.script_exists ? (
                                            <span style={{ color: 'var(--a-allin)' }}> · {tr('файл не найден', 'file missing')}</span>
                                          ) : null}
                                        </>
                                      )}
                                    </div>
                                    <div className="preset-item-actions">
                                      <button
                                        type="button"
                                        className="pd-btn xs ghost icon-only"
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          void handleExportSinglePreset(p);
                                        }}
                                        title={tr('Экспортировать этот шаблон (.pdpack.json)', 'Export this template (.pdpack.json)')}
                                        aria-label={tr(`Экспорт ${p.name}`, `Export ${p.name}`)}
                                      >
                                        <Download size={11} />
                                      </button>
                                      <button
                                        type="button"
                                        className="pd-btn xs ghost icon-only"
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          setMoveModal({
                                            scope: 'presets',
                                            id: p.preset_id,
                                            title: p.name,
                                            currentFolder: p.folder ?? '',
                                          });
                                          setMoveTargetFolder(p.folder ?? '');
                                        }}
                                        title={tr('Переместить в папку…', 'Move to folder…')}
                                        aria-label={tr(`Переместить ${p.name}`, `Move ${p.name}`)}
                                      >
                                        <FolderInput size={11} />
                                      </button>
                                      <button
                                        type="button"
                                        className="pd-btn xs ghost-danger icon-only"
                                        disabled={isThisRunning}
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          void handleDeletePreset(p);
                                        }}
                                        title={tr('Удалить общий шаблон', 'Delete shared template')}
                                        aria-label={tr(`Удалить ${p.name}`, `Delete ${p.name}`)}
                                      >
                                        <X size={11} />
                                      </button>
                                    </div>
                                  </div>
                                </div>
                              );
                            }}
                          />
                        ) : null}
                      </>
                    ) : null}
                  </div>
                );

                const renderRunsSection = (isFirst: boolean) => (
                  <div
                    className="res-side-section"
                    data-testid="res-runs-section"
                    style={isFirst ? undefined : { borderTop: '1px solid var(--line)', paddingTop: 8 }}
                  >
                    <div className="res-side-head">
                      <button
                        type="button"
                        className="res-side-toggle"
                        data-testid="res-runs-toggle"
                        aria-expanded={!runsSectionCollapsed}
                        onClick={() => setRunsSectionCollapsed((v) => !v)}
                      >
                        {runsSectionCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
                        <span>{tr('Отчёты этой базы', 'Reports in this DB')}</span>
                      </button>
                      <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                        <input
                          ref={importReportInputRef}
                          type="file"
                          accept=".json,.pdreport.json"
                          style={{ display: 'none' }}
                          onChange={(e) => void handleImportReportFile(e)}
                        />
                        <button
                          type="button"
                          className="pd-btn xs ghost icon-only"
                          onClick={() => importReportInputRef.current?.click()}
                          title={tr('Импортировать готовый отчёт (.pdreport.json)', 'Import shared report (.pdreport.json)')}
                          aria-label={tr('Импорт отчёта', 'Import report')}
                        >
                          <Upload size={12} />
                        </button>
                        <button
                          type="button"
                          className="pd-btn xs ghost icon-only"
                          onClick={() => openCreateFolder('runs', '')}
                          title={tr('Создать папку для отчётов', 'Create folder for reports')}
                          aria-label={tr('Новая папка отчётов', 'New report folder')}
                        >
                          <FolderPlus size={12} />
                        </button>
                        <span className="pd-badge" style={{ fontSize: 10 }}>
                          {kindFilter || sbQ ? `${filteredRuns.length}/${runs.length}` : runs.length}
                        </span>
                      </div>
                    </div>
                    {!runsSectionCollapsed ? (
                      <>
                        {runs.length > 0 || kindFilter ? (
                          <div style={{ marginBottom: 4 }}>
                            <PdSelect
                              fullWidth
                              size="sm"
                              ariaLabel={tr('Фильтр типа отчёта', 'Report kind filter')}
                              value={kindFilter}
                              options={[
                                { value: '', label: tr('Все типы', 'All types') },
                                { value: 'pots_report', label: tr('Банки и стеки', 'Pots & Stacks') },
                                { value: 'spin_report', label: tr('Спины cEV', 'Spins cEV') },
                                { value: 'dashboard', label: tr('Дашборды', 'Dashboards') },
                                { value: 'spot_map', label: tr('Карта спотов', 'Spot Map') },
                                { value: 'subjects_compare', label: tr('Сравнение субъектов', 'Subjects Compare') },
                                { value: 'distribution', label: tr('Распределения', 'Distributions') },
                                { value: 'table', label: tr('Таблицы', 'Tables') },
                                { value: 'range_13x13', label: tr('Диапазон 13×13', '13×13 Range') },
                                { value: 'antifraud_run', label: tr('Скрининг / Антифрод', 'Screening / AntiFraud') },
                                { value: 'antifraud_similarity', label: tr('Клоны и связи', 'Clones & Links') },
                              ]}
                              onChange={(val) => setKindFilter(val)}
                            />
                          </div>
                        ) : null}
                        <ResearchFolderTree
                          scope="runs"
                          folders={runFolders}
                          items={filteredRuns.map((r) => ({ ...r, id: r.run_id }))}
                          emptyText={tr(
                            'В этой базе пока нет сохранённых отчётов. Откройте «Банки и позиции», запустите шаблон или импортируйте .pdreport.json.',
                            'No saved reports in this DB yet. Open Pots & Positions, run a template, or import a .pdreport.json.'
                          )}
                          onCreateSubfolder={(parent) => openCreateFolder('runs', parent)}
                          onRenameFolder={(path) => openRenameFolder('runs', path)}
                          onDeleteFolder={(path) => void handleDeleteFolder('runs', path)}
                          onDropItemToFolder={(id, target) => void handleMoveItemToFolder('runs', id, target)}
                          renderItem={(r) => (
                            <div
                              className={`run-item-wrap ${selectedRunId === r.run_id ? 'active' : ''}`}
                              data-testid={`res-run-item-${r.run_id}`}
                              onClick={() => openSavedRunFromSidebar(r)}
                            >
                              <button
                                type="button"
                                className="run-item-trigger"
                                aria-current={selectedRunId === r.run_id ? 'true' : undefined}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  openSavedRunFromSidebar(r);
                                }}
                              >
                                <span className="run-item-title" title={r.title}>
                                  {r.title}
                                </span>
                              </button>
                              <div className="run-item-bottom">
                                <div className="run-item-meta">
                                  {kindLabel(r.kind, lang)} · {fmtDateCompact(r.created_at)}
                                </div>
                                <div className="run-item-inline-actions">
                                  <button
                                    type="button"
                                    className="pd-btn xs ghost icon-only"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      void handleExportSingleReport(r.run_id, r.title);
                                    }}
                                    title={tr('Экспортировать отчёт (.pdreport.json)', 'Export report (.pdreport.json)')}
                                    aria-label={tr(`Экспорт ${r.title}`, `Export ${r.title}`)}
                                  >
                                    <Download size={11} />
                                  </button>
                                  <button
                                    type="button"
                                    className="pd-btn xs ghost icon-only"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      setMoveModal({
                                        scope: 'runs',
                                        id: r.run_id,
                                        title: r.title,
                                        currentFolder: r.folder ?? '',
                                      });
                                      setMoveTargetFolder(r.folder ?? '');
                                    }}
                                    title={tr('Переместить в папку…', 'Move to folder…')}
                                    aria-label={tr(`Переместить ${r.title}`, `Move ${r.title}`)}
                                  >
                                    <FolderInput size={11} />
                                  </button>
                                </div>
                              </div>
                            </div>
                          )}
                        />
                      </>
                    ) : null}
                  </div>
                );

                return runs.length > 0 || Boolean(kindFilter) ? (
                  <>
                    {renderRunsSection(true)}
                    {renderPresetsSection(false)}
                  </>
                ) : (
                  <>
                    {renderPresetsSection(true)}
                    {renderRunsSection(false)}
                  </>
                );
              })()}
            </div>
          </aside>
          ) : null}

          <section className="pd-panel scroll-col">
            {isAnyScriptRunning ? (
              <div
                role="status"
                style={{
                  padding: '8px 12px',
                  borderBottom: '1px solid var(--accent-border)',
                  background: 'var(--accent-soft)',
                  display: 'flex',
                  alignItems: 'center',
                  gap: 10,
                  fontSize: 12.5,
                  flexWrap: 'wrap',
                }}
              >
                <span className="pop-eval-dot" />
                <b style={{ color: 'var(--accent)' }}>
                  {tr(`Выполняется «${runningLabel || 'Python'}»`, `Running "${runningLabel || 'Python'}"`)}
                </b>
                <span className="mono dim">{runningElapsedSec} {tr('с', 's')}</span>
                <button
                  type="button"
                  className="pd-btn xs"
                  style={{ marginLeft: 'auto' }}
                  onClick={handleCancelScript}
                  title={tr('Прервать выполнение скрипта', 'Cancel running script')}
                >
                  <X size={12} />
                  {tr('Отмена', 'Cancel')}
                </button>
              </div>
            ) : null}

            {runnerOpen ? (
              <div style={{ padding: 11, borderBottom: '1px solid var(--line)', background: 'var(--surface-sub)', display: 'grid', gap: 8 }}>
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap', gap: 6 }}>
                  <b style={{ fontSize: 13 }}>{tr('Запустить или сохранить Python-скрипт', 'Run or Save Python Script')}</b>
                </div>
                <div className="form-inline">
                  <button
                    type="button"
                    className="pd-btn sm"
                    onClick={() => void handlePickScriptFile()}
                    title={tr('Выбрать .py скрипт в Проводнике Windows', 'Select .py script')}
                  >
                    <FolderOpen size={13} />
                    {tr('Выбрать .py…', 'Browse .py…')}
                  </button>
                  <input
                    className="pd-input mono"
                    style={{ flex: '2 1 220px', fontSize: 12.5 }}
                    value={scriptPath}
                    onChange={(e) => setScriptPath(e.target.value)}
                    placeholder={tr('Путь к .py скрипту', 'Path to .py script')}
                  />
                  <input
                    className="pd-input mono"
                    style={{ flex: '1 1 120px', fontSize: 12.5 }}
                    value={scriptArgs}
                    onChange={(e) => setScriptArgs(e.target.value)}
                    placeholder="--game nlh"
                  />
                </div>
                <div className="form-inline" style={{ justifyContent: 'space-between' }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 10, flexWrap: 'wrap', flex: '1 1 280px' }}>
                    <input
                      className="pd-input"
                      style={{ flex: '1 1 170px', fontSize: 12.5 }}
                      value={presetName}
                      onChange={(e) => setPresetName(e.target.value)}
                      placeholder={tr('Название шаблона', 'Template name')}
                    />
                    <input
                      className="pd-input"
                      list="script-folder-suggestions"
                      style={{ flex: '1 1 140px', fontSize: 12.5 }}
                      value={scriptFolder}
                      onChange={(e) => setScriptFolder(e.target.value)}
                      placeholder={tr('Папка (напр. Постфлоп/Ривер)', 'Folder (e.g. Postflop/River)')}
                    />
                    <datalist id="script-folder-suggestions">
                      {Array.from(new Set([...presetFolders, ...runFolders])).map((f) => (
                        <option key={f} value={f} />
                      ))}
                    </datalist>
                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12, color: 'var(--dim)', cursor: 'pointer' }}>
                      <input
                        type="checkbox"
                        checked={saveAsPreset}
                        onChange={(e) => setSaveAsPreset(e.target.checked)}
                      />
                      {tr('Сохранить в шаблоны', 'Save as template')}
                    </label>
                  </div>
                  <div style={{ display: 'inline-flex', gap: 6 }}>
                    <button
                      type="button"
                      className="pd-btn sm"
                      disabled={savingPreset || running || !scriptPath.trim()}
                      onClick={() => void handleSaveScriptPreset()}
                      title={tr('Сохранить .py в общие шаблоны без немедленного запуска', 'Save .py to shared templates without running now')}
                    >
                      <BookmarkPlus size={13} />
                      {savingPreset ? tr('Сохранение...', 'Saving...') : tr('Сохранить шаблон', 'Save Template')}
                    </button>
                    <button
                      type="button"
                      className="pd-btn sm gold"
                      disabled={running || runningPresetId != null || !scriptPath.trim()}
                      onClick={() => void handleRunScript()}
                    >
                      <Play size={13} />
                      {running ? tr('Выполнение...', 'Running...') : tr('Запустить', 'Run')}
                    </button>
                  </div>
                </div>

                {scriptResult ? (
                  <div style={{ display: 'grid', gap: 6 }}>
                    <div style={{ display: 'flex', gap: 8, alignItems: 'center', fontSize: 12 }}>
                      <span className={`pd-badge ${scriptResult.success ? 'green' : 'red'}`}>
                        {tr('код', 'exit')} {scriptResult.exit_code}
                      </span>
                      <span className="dim">{Math.round(scriptResult.duration_ms)} {tr('мс', 'ms')}</span>
                      <span className="dim">{tr('Новых отчётов:', 'New reports:')} {scriptResult.new_runs.length}</span>
                    </div>
                    {scriptResult.stdout ? (
                      <pre className="console-out">{scriptResult.stdout}</pre>
                    ) : null}
                    {scriptResult.stderr ? (
                      <pre className="console-out" style={{ color: 'var(--a-allin)' }}>
                        {scriptResult.stderr}
                      </pre>
                    ) : null}
                  </div>
                ) : null}
              </div>
            ) : null}

            {!detail ? (
              <>
                <div className="pd-panel-head" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0, flex: '1 1 220px' }}>
                    <button
                      type="button"
                      className="pd-btn icon-only xs ghost"
                      onClick={() => setSidebarCollapsed((v) => !v)}
                      title={
                        sidebarCollapsed
                          ? tr('Показать список отчётов', 'Show reports sidebar')
                          : tr('Свернуть список отчётов (во всю ширину)', 'Collapse reports sidebar (full width)')
                      }
                    >
                      {sidebarCollapsed ? <PanelLeftOpen size={14} /> : <PanelLeftClose size={14} />}
                    </button>
                    <h2 className="pd-panel-title">
                      {tr('Отчёты и скрипты', 'Reports & Scripts')}
                    </h2>
                  </div>
                  {sidebarCollapsed ? (
                    <button
                      type="button"
                      className={`pd-btn xs ${runnerOpen ? 'active' : 'gold'}`}
                      onClick={() => setRunnerOpen((v) => !v)}
                    >
                      <Terminal size={12} />
                      {tr('+ Скрипт', '+ Script')}
                    </button>
                  ) : null}
                </div>
                <div className="scroll-body" style={{ display: 'flex', alignItems: 'center', justifyContent: 'center' }}>
                  <div className="res-empty-hub">
                    <div style={{ display: 'grid', gap: 5, textAlign: 'center' }}>
                      <b style={{ fontSize: 15 }}>
                        {tr('В этой базе пока нет рассчитанных отчётов', 'No computed reports in this database yet')}
                      </b>
                    </div>

                    <div className="res-preset-cards">
                      {scriptPresets.length > 5 || hubSearch.trim() ? (
                        <div style={{ position: 'relative', display: 'flex', alignItems: 'center' }}>
                          <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)', pointerEvents: 'none' }} />
                          <input
                            className="pd-input sm"
                            style={{ width: '100%', paddingLeft: 28 }}
                            value={hubSearch}
                            onChange={(e) => setHubSearch(e.target.value)}
                            placeholder={tr('Поиск шаблона…', 'Search templates…')}
                          />
                        </div>
                      ) : null}
                      {(!hubSearch.trim() ||
                        tr('Банки, позиции и стеки', 'Pots, Positions & Stacks')
                          .toLowerCase()
                          .includes(hubSearch.trim().toLowerCase())) ? (
                      <div className="res-preset-card" style={{ borderColor: 'var(--accent-border)' }}>
                        <div style={{ minWidth: 0, display: 'grid', gap: 2 }}>
                          <b style={{ fontSize: 13, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {tr('Банки, позиции и стеки', 'Pots, Positions & Stacks')}
                          </b>
                          <span className="faint" style={{ fontSize: 11.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', color: 'var(--accent)' }}>
                            {tr('Позиции, стеки, фильтры банков, MTT-входы', 'Positions, stacks, pot filters, MTT entries')}
                          </span>
                        </div>
                        <button
                          type="button"
                          className="pd-btn sm gold"
                          onClick={() => {
                            setPotsMounted(true);
                            setInnerTab('pots');
                          }}
                        >
                          <Play size={13} />
                          {tr('Открыть', 'Open')}
                        </button>
                      </div>
                      ) : null}

                      {hubFilteredPresets.map((p) => {
                        const isThisRunning = runningPresetId === p.preset_id;
                        const isPots = p.kind === 'pots_report';
                        const runnable = isPots || p.script_exists || p.has_embedded_code;
                        return (
                          <div key={p.preset_id} className="res-preset-card">
                            <div style={{ minWidth: 0, display: 'grid', gap: 2 }}>
                              <b style={{ fontSize: 13, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                {p.name}
                              </b>
                              <span className="faint mono" style={{ fontSize: 11, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                {isPots ? (
                                  <span style={{ color: 'var(--accent)', fontFamily: 'var(--font-ui)' }}>
                                    {tr('Банки и позиции', 'Pots & Positions')}
                                  </span>
                                ) : (
                                  <>
                                    {p.script_path ? fileBasename(p.script_path) : tr('Встроенный .py', 'Embedded .py')}
                                    {p.has_embedded_code ? ` · ${tr('код встроен', 'code embedded')}` : ''}
                                  </>
                                )}
                              </span>
                            </div>
                            <button
                              type="button"
                              className="pd-btn sm gold"
                              disabled={!runnable || running || runningPresetId != null}
                              onClick={() => void handleRunPreset(p)}
                            >
                              <Play size={13} />
                              {isThisRunning
                                ? tr('Запуск...', 'Running...')
                                : isPots
                                  ? tr('Открыть', 'Open')
                                  : tr('Запустить по этой базе', 'Run on this DB')}
                            </button>
                          </div>
                        );
                      })}
                    </div>

                    <div style={{ display: 'flex', justifyContent: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        type="button"
                        className="pd-btn sm gold"
                        onClick={() => setRunnerOpen(true)}
                      >
                        <Terminal size={13} />
                        {tr('Добавить Python-шаблон или скрипт', 'Add Python Template or Script')}
                      </button>
                    </div>
                  </div>
                </div>
              </>
            ) : (
              <>
                <div className="pd-panel-head" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0, flex: '1 1 220px' }}>
                    <button
                      type="button"
                      className="pd-btn icon-only xs ghost"
                      onClick={() => setSidebarCollapsed((v) => !v)}
                      title={
                        sidebarCollapsed
                          ? tr('Показать список отчётов', 'Show reports sidebar')
                          : tr('Свернуть список отчётов (во всю ширину)', 'Collapse reports sidebar (full width)')
                      }
                    >
                      {sidebarCollapsed ? <PanelLeftOpen size={14} /> : <PanelLeftClose size={14} />}
                    </button>
                    <div style={{ minWidth: 0 }}>
                      <h2 className="pd-panel-title">
                        {detail.title}
                        <span className="pd-badge gold">{kindLabel(detail.kind, lang)}</span>
                        {detail.is_stale ||
                        (detail.db_uuid &&
                          currentDbUuid &&
                          detail.db_uuid !== currentDbUuid) ||
                        (detail.db_snapshot_sig &&
                          currentDbSig &&
                          detail.db_snapshot_sig !== currentDbSig) ? (
                          <span
                            className="pd-badge"
                            data-testid="report-stale-badge"
                            style={{
                              borderColor: 'rgba(245, 179, 66, 0.55)',
                              color: '#f5b342',
                              background: 'rgba(245, 179, 66, 0.12)',
                            }}
                            title={tr(
                              'С момента расчёта этого снимка в базу добавились или изменились раздачи',
                              'Hands were added or changed in the database since this snapshot was computed'
                            )}
                          >
                            {tr('База обновилась', 'DB updated')}
                          </span>
                        ) : null}
                      </h2>
                      <div
                        className="dim"
                        style={{ fontSize: 12, marginTop: 2 }}
                        title={detail.script_path ? cleanPath(detail.script_path) : undefined}
                      >
                        {detail.script_path ? fileBasename(detail.script_path) : tr('Встроенный расчёт', 'Built-in calculation')} ·{' '}
                        {fmtDateCompact(detail.created_at)}
                      </div>
                    </div>
                  </div>
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flex: 'none', flexWrap: 'wrap' }}>
                    {sidebarCollapsed ? (
                      <button
                        type="button"
                        className={`pd-btn xs ${runnerOpen ? 'active' : 'gold'}`}
                        onClick={() => setRunnerOpen((v) => !v)}
                      >
                        <Terminal size={12} />
                        {tr('+ Скрипт', '+ Script')}
                      </button>
                    ) : null}
                    {detail.script_path?.trim() ? (
                      <button
                        type="button"
                        className={`pd-btn xs ${isDetailInPresets ? 'active' : ''}`}
                        disabled={savingPreset}
                        onClick={() => void handlePromoteDetailToPreset()}
                        title={tr(
                          'Сохранить скрипт этого отчёта в общие шаблоны — будет доступен на любой базе и в .pdpack.json',
                          'Save this report script as a global template — reusable across all databases and .pdpack.json'
                        )}
                      >
                        <Star size={12} fill={isDetailInPresets ? 'currentColor' : 'none'} />
                        {isDetailInPresets ? tr('В шаблонах ✓', 'In Templates ✓') : tr('В шаблоны', 'Save Template')}
                      </button>
                    ) : null}
                    {(() => {
                      if (!detail) return null;
                      const kind = detail.kind;
                      const payload = detail.payload as
                        | {
                            blocks?: Array<{ type?: string }>;
                            tabs?: Array<{ blocks?: Array<{ type?: string }> }>;
                          }
                        | null
                        | undefined;
                      const hasInteractiveBlock = (blocks?: Array<{ type?: string }>) =>
                        Array.isArray(blocks) &&
                        blocks.some(
                          (b) =>
                            b?.type === 'matrix' ||
                            b?.type === 'spot_map' ||
                            b?.type === 'subjects_compare' ||
                            b?.type === 'bars'
                        );
                      const supportsToggles =
                        kind === 'spot_map' ||
                        kind === 'subjects_compare' ||
                        (Boolean(payload && typeof payload === 'object') &&
                          (hasInteractiveBlock(payload?.blocks) ||
                            (Array.isArray(payload?.tabs) &&
                              payload.tabs.some((t) => hasInteractiveBlock(t?.blocks)))));
                      return supportsToggles ? (
                        <ReportDisplayToggles
                          showFractions={showFractions}
                          onToggleFractions={() => setShowFractions((v) => !v)}
                          showDeltas={showDeltas}
                          onToggleDeltas={() => setShowDeltas((v) => !v)}
                        />
                      ) : null;
                    })()}
                    {canOpenDetailInTab(detail.kind) ? (
                      <button
                        type="button"
                        className="pd-btn xs gold"
                        data-testid="report-open-in-tab-btn"
                        onClick={() => openDetailInTab(detail)}
                        title={tr(
                          'Открыть этот сохранённый снимок в интерактивной вкладке без пересчёта',
                          'Open this saved snapshot in its interactive tab without recomputing'
                        )}
                      >
                        <ExternalLink size={12} />
                        {tr('Открыть во вкладке', 'Open in tab')}
                      </button>
                    ) : null}
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() => void handleExportSingleReport(detail.run_id, detail.title)}
                      title={tr('Экспортировать этот отчёт (.pdreport.json)', 'Export this report (.pdreport.json)')}
                    >
                      <Download size={12} />
                      {tr('Экспорт', 'Export')}
                    </button>
                    <button
                      type="button"
                      className="pd-btn xs ghost-danger"
                      onClick={() => void handleDeleteRun(detail.run_id, detail.title)}
                    >
                      <Trash2 size={13} />
                      {tr('Удалить', 'Delete')}
                    </button>
                  </div>
                </div>

                <div className="scroll-body rep-scroll-surface">
                  <ErrorBoundary scopeLabel={tr('Отчёт исследования', 'Research Report')} resetKey={detail.run_id} compact>
                    <ReportCanvas
                      key={detail.run_id}
                      kind={detail.kind}
                      payload={detail.payload}
                      onOpenHands={openHandsDirect}
                      showFractions={showFractions}
                      showDeltas={showDeltas}
                      compareTransposed={savedCompareTransposed}
                      onToggleCompareTransposed={() => setSavedCompareTransposed((v) => !v)}
                    />
                  </ErrorBoundary>
                </div>
              </>
            )}
          </section>
        </div>
      ) : null}

      {/* INNER TAB 3: Unified Anti-Fraud Security Workspace (lazy-mounted once, kept alive across tab switches!) */}
      {antiFraudMounted ? (
        <div
          className="af-flex-pane"
          style={{
            display: innerTab === 'antifraud' ? undefined : 'none',
            gap: 8,
          }}
        >
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
            <div className="pd-seg" role="tablist" aria-label={tr('Режимы антифрода', 'Anti-Fraud modes')}>
              <button
                type="button"
                role="tab"
                aria-selected={antiFraudSubTab === 'screening'}
                aria-pressed={antiFraudSubTab === 'screening'}
                onClick={() => {
                  setScreeningMounted(true);
                  setAntiFraudSubTab('screening');
                }}
              >
                <ShieldAlert size={12} style={{ marginRight: 5, verticalAlign: -1 }} />
                {tr('Скрининг по профилю (JSON)', 'Profile Screening (JSON)')}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={antiFraudSubTab === 'similarity'}
                aria-pressed={antiFraudSubTab === 'similarity'}
                onClick={() => {
                  setSimilarityMounted(true);
                  setAntiFraudSubTab('similarity');
                }}
              >
                <GitCompare size={12} style={{ marginRight: 5, verticalAlign: -1 }} />
                {tr('Клоны и связи (6 осей)', 'Clones & Links (6 axes)')}
              </button>
            </div>
            <span className="faint" style={{ fontSize: 11.5 }}>
              {antiFraudSubTab === 'screening'
                ? tr(
                    'Правила JSON (Отбор → Подтверждение → Вето) и пометки аналитика.',
                    'JSON rules (Reduce → Prove → Veto) and analyst marks.'
                  )
                : tr(
                    '6-осевой отпечаток, общие столы, смена аккаунта и H2H-аномалии.',
                    '6-axis fingerprint, shared tables, account handoff, and H2H anomalies.'
                  )}
            </span>
          </div>

          {screeningMounted ? (
            <div
              className="af-flex-pane"
              style={{
                display: antiFraudSubTab === 'screening' ? undefined : 'none',
              }}
            >
              <FieldScreeningPanel
                visible={visible && innerTab === 'antifraud' && antiFraudSubTab === 'screening'}
                dbKey={dbKey}
                dbIdentity={stableDb}
                filter={filter}
                runFolders={runFolders}
                loadedRun={loadedScreeningRun}
                onConsumedLoadedRun={clearLoadedScreeningRun}
                onSavedRun={handleChildSavedRun}
                onOpenHand={onOpenHand}
                onInspectSimilarity={(pid, pname) => {
                  setSimSeedPlayerId(pid);
                  setSimSeedPlayerName(pname || null);
                  setSimilarityMounted(true);
                  setAntiFraudSubTab('similarity');
                }}
                onNotify={onNotify}
              />
            </div>
          ) : null}

          {similarityMounted ? (
            <div
              className="af-flex-pane"
              style={{
                display: antiFraudSubTab === 'similarity' ? undefined : 'none',
              }}
            >
              <PlayerSimilarityPanel
                visible={visible && innerTab === 'antifraud' && antiFraudSubTab === 'similarity'}
                dbKey={dbKey}
                dbIdentity={stableDb}
                filter={filter}
                runFolders={runFolders}
                loadedRun={loadedSimilarityRun}
                onConsumedLoadedRun={clearLoadedSimilarityRun}
                onSavedRun={handleChildSavedRun}
                initialPlayerId={simSeedPlayerId}
                initialPlayerName={simSeedPlayerName}
                onNotify={onNotify}
              />
            </div>
          ) : null}
        </div>
      ) : null}

      {/* INNER TAB 4 (LAST, GLOWING): Native Bulochka.gg Vychitka (lazy-mounted once, then kept alive for 0ms return!) */}
      {!IS_OFFLINE_BUILD && !isOfflineEdition() && vychitkaMounted ? (
        <div
          className="pots-tab-slot"
          style={{
            display: innerTab === 'vychitka' ? 'flex' : 'none',
          }}
        >
          <BulochkaVychitkaPanel
            visible={visible && innerTab === 'vychitka'}
            dbKey={dbKey}
            dbIdentity={stableDb}
            totalHands={totalHands}
            subject={subject}
            subjectLabel={subjectLabel}
            filter={filter}
            bulochkaStatus={bulochkaStatus}
            pendingHandUids={pendingVychitkaHands}
            pendingSpotLabel={pendingVychitkaLabel}
            onClearPendingHands={onClearPendingVychitka}
            pendingStudySetId={pendingStudySetId}
            pendingVychitkaMode={pendingVychitkaMode}
            onConsumedPendingStudySet={onConsumedPendingStudySet}
            onBulochkaChanged={() => onBulochkaChanged?.()}
            onSubjectsChanged={onSubjectsChanged}
            onOpenSettings={() => onOpenSettings?.()}
            onOpenExport={onOpenExport}
            onNotify={onNotify}
          />
        </div>
      ) : null}

      {/* Create / Rename Nested Folder Modal */}
      <Modal
        open={folderModal != null}
        onClose={() => !folderBusy && setFolderModal(null)}
        title={
          folderModal?.mode === 'rename'
            ? tr(`Переименовать папку «${folderModal.oldPath}»`, `Rename folder "${folderModal.oldPath}"`)
            : folderModal?.parentPath
              ? tr(`Новая подпапка в «${folderModal.parentPath}»`, `New subfolder in "${folderModal.parentPath}"`)
              : tr('Новая папка', 'New Folder')
        }
      >
        <form onSubmit={(e) => void handleSubmitFolderModal(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>
              {tr(
                'Название папки (вложенные через /)',
                'Folder name (use / for nested)'
              )}
            </span>
            <input
              className="pd-input"
              required
              autoFocus
              value={folderInput}
              onChange={(e) => setFolderInput(e.target.value)}
              placeholder={tr('Например: Постфлоп', 'e.g. Postflop')}
            />
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
            <button type="button" className="pd-btn" disabled={folderBusy} onClick={() => setFolderModal(null)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button type="submit" className="pd-btn gold" disabled={folderBusy || !folderInput.trim()}>
              {folderBusy ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>

      {/* Move Template / Report to Folder Modal */}
      <Modal
        open={moveModal != null}
        onClose={() => !folderBusy && setMoveModal(null)}
        title={tr(`Переместить «${moveModal?.title ?? ''}»`, `Move "${moveModal?.title ?? ''}"`)}
      >
        <form onSubmit={(e) => void handleConfirmMoveModal(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Целевая папка', 'Target folder')}</span>
            <input
              className="pd-input"
              list="move-folder-suggestions"
              autoFocus
              value={moveTargetFolder}
              onChange={(e) => setMoveTargetFolder(e.target.value)}
              placeholder={tr('Корень (без папки)', 'Root (no folder)')}
            />
            <datalist id="move-folder-suggestions">
              {(moveModal?.scope === 'presets' ? presetFolders : runFolders).map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              type="button"
              className={`pd-btn xs ${moveTargetFolder === '' ? 'active' : ''}`}
              onClick={() => setMoveTargetFolder('')}
            >
              {tr('Корень', 'Root')}
            </button>
            {(moveModal?.scope === 'presets' ? presetFolders : runFolders).map((f) => (
              <button
                key={f}
                type="button"
                className={`pd-btn xs ${moveTargetFolder === f ? 'active' : ''}`}
                onClick={() => setMoveTargetFolder(f)}
              >
                {f}
              </button>
            ))}
          </div>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={folderBusy} onClick={() => setMoveModal(null)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button type="submit" className="pd-btn gold" disabled={folderBusy}>
              {folderBusy ? tr('Перемещаю…', 'Moving…') : tr('Переместить', 'Move')}
            </button>
          </div>
        </form>
      </Modal>

      {/* Agent Guide Modal (concise pointer to docs/AGENT-RESEARCH-AND-STATS-GUIDE.md + Anti-Fraud customization) */}
      <Modal
        open={guideOpen}
        onClose={() => setGuideOpen(false)}
        title={tr('Инструкция для AI-агента: статы, ресерчи и антифрод', 'AI Agent Guide: Stats, Research & Anti-Fraud')}
        footer={
          <button type="button" className="pd-btn sm gold" onClick={() => setGuideOpen(false)}>
            {tr('Понятно', 'Got it')}
          </button>
        }
      >
        <div className="res-guide-box">
          <div>
            {tr(
              'Отдайте AI-агенту (Antigravity, Claude Code, Codex, Opus) путь к полному руководству — в нём точные схемы статов, Python SDK поверх',
              'Give your AI agent (Antigravity, Claude Code, Codex, Opus) the path to the full guide — it contains exact stat schemas, Python SDK over'
            )}{' '}
            <span className="mono">pokerdesk.dll</span>{' '}
            {tr('и кастомизация антифрода:', 'and anti-fraud customization:')}
          </div>
          <div className="res-guide-path">
            <span>{displayGuidePath}</span>
            <button type="button" className="pd-btn xs" onClick={copyGuidePath}>
              <Copy size={12} />
              {tr('Копировать', 'Copy')}
            </button>
          </div>
          <div>
            <b>{tr('1. Новые статы и попапы (HTTP + оффлайн SDK):', '1. Custom Stats & Popups (HTTP + Offline SDK):')}</b>{' '}
            {tr('в UI —', 'in UI —')} <span className="mono">{tr('Попапы → + Стат / ⋯ → Новый стат', 'Popups → + Stat / ⋯ → New Stat')}</span>.{' '}
            {tr('В песочнице / Codex Work Mode без', 'In sandboxed / Codex Work Mode without')} <span className="mono">127.0.0.1</span>{' '}
            {tr('агент работает полностью оффлайн через', 'the agent works completely offline via')}{' '}
            <span className="mono">bindings/python/pokerdesk.py</span> (<span className="mono">preview_stat</span>,{' '}
            <span className="mono">save_custom_stat</span>, <span className="mono">add_stat_to_popup</span>,{' '}
            <span className="mono">save_popup</span>){' '}
            {tr('напрямую с', 'directly against')} <span className="mono">config.sqlite</span> (
            {tr('открытый UI сам подхватит изменения). При доступном HTTP:', 'the open UI hot-reloads automatically). When HTTP is reachable:')}{' '}
            <span className="mono">POST /api/stats/preview</span> / <span className="mono">POST /api/stats/custom</span>.
          </div>
          <div>
            <b>{tr('2. Python-ресерчи (вкладка «Отчёты и скрипты»):', '2. Python Research ("Reports & Scripts"):')}</b>{' '}
            {tr('агент подключает', 'agent imports')} <span className="mono">bindings/python/pokerdesk.py</span>,{' '}
            {tr('читает', 'reads')} <span className="mono">.pddb</span>{' '}
            {tr('через zero-copy', 'via zero-copy')} <span className="mono">scan_hands_raw</span> / <span className="mono">scan_player_hands_raw</span>{' '}
            {tr('и сохраняет отчёт через', 'and calls')} <span className="mono">db.save_research_run(...)</span>{' '}
            {tr('— дашборд сразу появляется здесь с кликабельными раздачами.', '— the dashboard appears here immediately with clickable hands.')}
          </div>
          <div>
            <b>{tr('3. Антифрод — что кастомизируется (раздел 5 инструкции):', '3. Anti-Fraud — What Can Be Customized (Section 5):')}</b>{' '}
            <br />• <b>{tr('Скрининг по профилю:', 'Profile Screening:')}</b>{' '}
            {tr('полностью настраивается через JSON (свои оси ', '100% customizable via JSON (custom axes ')}
            <span className="mono">values</span>
            {tr(', слои ', ', layers ')}
            <span className="mono">reduce / prove / veto</span>
            {tr(', пороги и мин. выборка). Подключается кнопкой «Файл JSON…» во вкладке «Антифрод».', ', thresholds & minHands). Load via "JSON File…" in Anti-Fraud.')}
            <br />• <b>{tr('Клоны и связи (6 осей):', 'Clones & Links (6 axes):')}</b>{' '}
            {tr(
              'встроенный 6-осевой отпечаток использует дефолтный набор статов и сайзингов. Если под ваш рум/дисциплину нужны другие оси, веса, тайминги или правила софтплея — попросите агента написать кастомный Python-детектор по разделу 5.2 (отчёт ляжет в «Отчёты и скрипты»).',
              'the built-in 6-axis fingerprint uses default stats and sizing buckets. If your room/format needs custom axes, weights, timing tells, or collusion rules, ask your agent to build a custom Python detector using Section 5.2 (saves into Reports & Scripts).'
            )}
          </div>
        </div>
      </Modal>

      <Modal
        open={Boolean(scriptApprovalModal)}
        onClose={() => setScriptApprovalModal(null)}
        title={tr('Подтверждение запуска Python-скрипта', 'Confirm Python Script Execution')}
        size="wide"
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm"
              onClick={() => setScriptApprovalModal(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm gold"
              onClick={() => {
                if (!scriptApprovalModal) return;
                const { preset, codeInfo } = scriptApprovalModal;
                setScriptApprovalModal(null);
                void handleRunPreset(preset, codeInfo.sha256);
              }}
            >
              <Play size={13} />
              {tr('Доверять и запустить', 'Trust & Run')}
            </button>
          </>
        }
      >
        {scriptApprovalModal ? (
          <div style={{ display: 'grid', gap: 10 }}>
            <div style={{ fontSize: 12.5, lineHeight: 1.45 }}>
              <b>{scriptApprovalModal.codeInfo.name || scriptApprovalModal.preset.name}</b>
              <div className="faint" style={{ marginTop: 4 }}>
                {tr(
                  'Этот шаблон импортирован или не привязан к локальному .py-файлу на диске. Проверьте код перед первым запуском — после подтверждения этот SHA-256 запомнится как доверенный:',
                  'This template was imported or has no local .py file on disk. Review the code before first execution — once confirmed, this SHA-256 hash will be remembered as trusted:'
                )}
              </div>
            </div>
            <div
              className="mono"
              style={{
                fontSize: 11,
                color: 'var(--dim)',
                background: 'var(--bg-2)',
                border: '1px solid var(--border)',
                borderRadius: 6,
                padding: '6px 9px',
                wordBreak: 'break-all',
              }}
            >
              SHA-256: {scriptApprovalModal.codeInfo.sha256}
              {scriptApprovalModal.codeInfo.default_args?.length ? (
                <div style={{ marginTop: 4 }}>
                  {tr('Аргументы: ', 'Args: ')}
                  {JSON.stringify(scriptApprovalModal.codeInfo.default_args)}
                </div>
              ) : null}
            </div>
            <pre
              className="mono"
              style={{
                margin: 0,
                maxHeight: 340,
                overflow: 'auto',
                background: '#0d0f11',
                border: '1px solid var(--border)',
                borderRadius: 6,
                padding: '10px 12px',
                fontSize: 11.5,
                lineHeight: 1.45,
                whiteSpace: 'pre-wrap',
                wordBreak: 'break-word',
              }}
            >
              {scriptApprovalModal.codeInfo.script_code}
            </pre>
          </div>
        ) : null}
      </Modal>

      <Modal
        open={confirmDialog != null}
        onClose={() => {
          if (!confirmBusy) setConfirmDialog(null);
        }}
        title={confirmDialog?.title ?? ''}
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm ghost"
              disabled={confirmBusy}
              onClick={() => setConfirmDialog(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm danger"
              disabled={confirmBusy}
              onClick={async () => {
                if (!confirmDialog || confirmBusy) return;
                setConfirmBusy(true);
                try {
                  await confirmDialog.onConfirm();
                  setConfirmDialog(null);
                } finally {
                  setConfirmBusy(false);
                }
              }}
            >
              {confirmBusy ? tr('Удаляю…', 'Deleting…') : (confirmDialog?.confirmLabel ?? tr('Удалить', 'Delete'))}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>{confirmDialog?.message}</p>
      </Modal>
    </div>
  );
};
