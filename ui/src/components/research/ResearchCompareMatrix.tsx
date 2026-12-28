import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeftRight,
  BookmarkPlus,
  Check,
  Play,
  Plus,
  Save,
  Search,
  SlidersHorizontal,
  Star,
  Trash2,
  TrendingUp,
  X,
} from 'lucide-react';
import { api, formatSaveResearchError } from '../../api/client';
import { collectAllGroupNames, matchesMultiTokenSearch, normalizeGroupPath } from '../../utils/listGrouping';
import { deltaHeatStyle } from './ReportCanvas';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../../config/edition';
import type {
  AliasDto,
  BulochkaStatusDto,
  CohortDto,
  FilterSpec,
  HandSet,
  OpenHandFn,
  PlayerDto,
  PopupStatItemDto,
  PopupStatPageDto,
  PopupSummaryDto,
  ResearchCompareCellDto,
  ResearchComparePayloadDto,
  ResearchCompareStatReq,
  ResearchPresetDto,
  ResearchRunDetail,
  StatCatalogItem,
  StudySetMode,
  SubjectSpec,
} from '../../api/types';
import { ALIAS_ROOM_OPTIONS, AliasEditorModal } from '../AliasEditorModal';
import { CellInspectorDrawer } from '../popups/CellInspectorDrawer';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import { useI18n } from '../../i18n';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { fmtDateCompact, fmtInt, fmtNum, fmtSigned, fmtSignedBb, roomLabel } from '../../utils/format';

interface SelectedCustomStat {
  stat_id: string;
  label: string;
  popup_id?: number | null;
  source_name?: string;
}

const DEFAULT_CUSTOM_STATS: SelectedCustomStat[] = [
  { stat_id: 'VPIP', label: 'VPIP', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'PFR', label: 'PFR', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'RFI', label: 'RFI', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'WWSF', label: 'WWSF', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'WTSD', label: 'WTSD', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'WSD', label: 'W$SD', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'BB_PER_100', label: 'bb/100', popup_id: null, source_name: 'Каталог' },
  { stat_id: 'EV_BB_PER_100', label: 'EV bb/100', popup_id: null, source_name: 'Каталог' },
];

const MAX_COMPARE_STATS = 150;

interface MatrixSubject {
  id: string;
  label: string;
  kindTag: 'Пул' | 'Когорта' | 'Алиас' | 'Игрок';
  spec: SubjectSpec;
}

type StatPresetId = 'core' | 'rfi' | 'preflop' | 'postflop' | 'custom';

const STAT_PRESETS: Record<Exclude<StatPresetId, 'custom'>, { label: string; stats: ResearchCompareStatReq[] }> = {
  core: {
    label: 'База (10)',
    stats: [
      { stat_id: 'HANDS', label: 'Hands' },
      { stat_id: 'VPIP', label: 'VPIP' },
      { stat_id: 'PFR', label: 'PFR' },
      { stat_id: 'THREEBET', label: '3Bet' },
      { stat_id: 'CBET_FLOP', label: 'CBet F' },
      { stat_id: 'AFQ', label: 'AFq' },
      { stat_id: 'WWSF', label: 'WWSF' },
      { stat_id: 'WTSD', label: 'WTSD' },
      { stat_id: 'WSD', label: 'W$SD' },
      { stat_id: 'BB_PER_100', label: 'bb/100' },
    ],
  },
  rfi: {
    label: 'RFI (11)',
    stats: [
      { stat_id: 'RFI', label: 'RFI Total' },
      { stat_id: 'RFI_EP_10M', label: 'RFI EP (10m)' },
      { stat_id: 'RFI_EP1', label: 'RFI EP1' },
      { stat_id: 'RFI_EP2', label: 'RFI EP2' },
      { stat_id: 'RFI_MP', label: 'RFI MP' },
      { stat_id: 'RFI_LJ', label: 'RFI LJ' },
      { stat_id: 'RFI_HJ', label: 'RFI HJ' },
      { stat_id: 'RFI_CO', label: 'RFI CO' },
      { stat_id: 'RFI_BTN', label: 'RFI BTN' },
      { stat_id: 'RFI_SB', label: 'RFI SB' },
      { stat_id: 'RFI_HU', label: 'RFI HU' },
    ],
  },
  preflop: {
    label: 'Префлоп (14)',
    stats: [
      { stat_id: 'LIMP', label: 'Limp' },
      { stat_id: 'ISO_RAISE', label: 'Iso Raise' },
      { stat_id: 'COLD_CALL', label: 'Cold Call' },
      { stat_id: 'THREEBET', label: '3Bet' },
      { stat_id: 'SQUEEZE', label: 'Squeeze' },
      { stat_id: 'FOLD_TO_3BET', label: 'Fold vs 3B' },
      { stat_id: 'CALL_3BET', label: 'Call 3B' },
      { stat_id: 'FOURBET', label: '4Bet' },
      { stat_id: 'BB_FOLD_VS_OPEN', label: 'BB Fold' },
      { stat_id: 'BB_CALL_VS_OPEN', label: 'BB Call' },
      { stat_id: 'BB_3BET_VS_OPEN', label: 'BB 3B' },
      { stat_id: 'SB_FOLD_VS_OPEN', label: 'SB Fold' },
      { stat_id: 'SB_CALL_VS_OPEN', label: 'SB Call' },
      { stat_id: 'SB_3BET_VS_OPEN', label: 'SB 3B' },
    ],
  },
  postflop: {
    label: 'Постфлоп (15)',
    stats: [
      { stat_id: 'CBET_FLOP', label: 'CBet F' },
      { stat_id: 'CBET_TURN', label: 'CBet T' },
      { stat_id: 'CBET_RIVER', label: 'CBet R' },
      { stat_id: 'DELAYED_CBET_TURN', label: 'Delay CB' },
      { stat_id: 'FOLD_TO_CBET_FLOP', label: 'Fold CB F' },
      { stat_id: 'CALL_CBET_FLOP', label: 'Call CB F' },
      { stat_id: 'RAISE_CBET_FLOP', label: 'Raise CB F' },
      { stat_id: 'FOLD_TO_CBET_TURN', label: 'Fold CB T' },
      { stat_id: 'FOLD_TO_CBET_RIVER', label: 'Fold CB R' },
      { stat_id: 'DONK_FLOP', label: 'Donk F' },
      { stat_id: 'PROBE_TURN', label: 'Probe T' },
      { stat_id: 'PROBE_RIVER', label: 'Probe R' },
      { stat_id: 'FLOAT_TURN', label: 'Float T' },
      { stat_id: 'FLOAT_RIVER', label: 'Float R' },
      { stat_id: 'CHECK_RAISE_FLOP', label: 'XR F' },
    ],
  },
};

function stripPct(display?: string): string {
  if (!display) return '--';
  return display.endsWith('%') ? display.slice(0, -1) : display;
}

interface ResearchCompareMatrixProps {
  visible?: boolean;
  dbKey: string;
  dbIdentity?: string;
  hasActiveDb?: boolean;
  subjectsRev?: number;
  presetsRev?: number;
  sizingRev?: number;
  catalog?: StatCatalogItem[];
  filter: FilterSpec | null;
  runFolders?: string[];
  loadedRun?: ResearchRunDetail | null;
  onConsumedLoadedRun?: () => void;
  bulochkaStatus?: BulochkaStatusDto | null;
  onSendHandsToVychitka?: (handUids: number[], spotLabel: string) => void;
  onOpenStudySet?: (setId: string, mode: StudySetMode) => void;
  onOpenHand: OpenHandFn;
  onSavedRun?: (runId: number) => void;
  onPresetsChanged?: () => void;
  onSubjectsChanged?: () => Promise<void>;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const ResearchCompareMatrix: React.FC<ResearchCompareMatrixProps> = ({
  visible = true,
  dbKey,
  dbIdentity,
  hasActiveDb,
  subjectsRev = 0,
  presetsRev = 0,
  sizingRev = 0,
  catalog: externalCatalog,
  filter,
  runFolders = [],
  loadedRun = null,
  onConsumedLoadedRun,
  bulochkaStatus = null,
  onSendHandsToVychitka,
  onOpenStudySet,
  onOpenHand,
  onSavedRun,
  onPresetsChanged,
  onSubjectsChanged,
  onNotify,
}) => {
  const { tr } = useI18n();
  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:]*$/, '') : '');
  const dbActive = hasActiveDb ?? Boolean(stableDb && !stableDb.startsWith('none'));
  const [players, setPlayers] = useState<PlayerDto[]>([]);
  const [totalPlayersInDb, setTotalPlayersInDb] = useState(0);
  const [playerSearchTotal, setPlayerSearchTotal] = useState(0);
  const [playerRoomFilter, setPlayerRoomFilter] = useState('');
  const [playerOffset, setPlayerOffset] = useState(0);
  const [playersLoading, setPlayersLoading] = useState(false);
  const [playersLoadingMore, setPlayersLoadingMore] = useState(false);
  const [aliasEditorOpen, setAliasEditorOpen] = useState(false);
  const [aliases, setAliases] = useState<AliasDto[]>([]);
  const [aliasFolders, setAliasFolders] = useState<string[]>([]);
  const [cohorts, setCohorts] = useState<CohortDto[]>([]);
  const aliasExistingFolders = useMemo(
    () => collectAllGroupNames(aliases, aliasFolders),
    [aliases, aliasFolders]
  );
  const [catalog, setCatalog] = useState<StatCatalogItem[]>([]);
  const [popups, setPopups] = useState<PopupSummaryDto[]>([]);

  // Global Compare Matrix stat templates (shared across ALL databases in config.sqlite)
  const [matrixPresets, setMatrixPresets] = useState<ResearchPresetDto[]>([]);
  const [activeMatrixPresetId, setActiveMatrixPresetId] = useState<number | null>(null);
  const [confirmDeletePreset, setConfirmDeletePreset] = useState<ResearchPresetDto | null>(null);
  const [deletingPreset, setDeletingPreset] = useState(false);
  const [saveTplOpen, setSaveTplOpen] = useState(false);
  const [saveTplName, setSaveTplName] = useState('');
  const [savingTpl, setSavingTpl] = useState(false);
  const saveTplPopoverRef = useRef<HTMLDivElement | null>(null);

  const [subjects, setSubjects] = useState<MatrixSubject[]>([]);
  const [refSubjectId, setRefSubjectId] = useState<string>('pool');
  const [preset, setPreset] = useState<StatPresetId>('core');
  const [customStats, setCustomStats] = useState<SelectedCustomStat[]>(DEFAULT_CUSTOM_STATS);
  const [transposed, setTransposed] = useState(false);
  const [showDeltas, setShowDeltas] = useState(false);

  const [addOpen, setAddOpen] = useState(false);
  const [addTab, setAddTab] = useState<'groups' | 'players'>('groups');
  const [addGroupSearch, setAddGroupSearch] = useState('');
  const [addGroupFilter, setAddGroupFilter] = useState<'all' | 'cohorts' | 'aliases'>('all');
  const [playerSearch, setPlayerSearch] = useState('');
  const addPopoverRef = useRef<HTMLDivElement | null>(null);
  const [addPopoverLeft, setAddPopoverLeft] = useState<number>(0);

  useLayoutEffect(() => {
    if (!addOpen) return;
    const recalc = () => {
      const anchor = addPopoverRef.current;
      if (!anchor) return;
      const r = anchor.getBoundingClientRect();
      const vw = window.innerWidth;
      const popW = Math.min(390, vw - 24);
      const clampedLeft = Math.max(12, Math.min(r.left, vw - popW - 12));
      setAddPopoverLeft(Math.round(clampedLeft - r.left));
    };
    recalc();
    window.addEventListener('resize', recalc);
    return () => window.removeEventListener('resize', recalc);
  }, [addOpen, subjects.length]);

  // Scalable 3-column Stat Picker Modal state (handles 7k–100k+ stats across all popups)
  const [statPickerOpen, setStatPickerOpen] = useState(false);
  const [draftStats, setDraftStats] = useState<SelectedCustomStat[]>(DEFAULT_CUSTOM_STATS);
  const [pickerSource, setPickerSource] = useState<'catalog' | number>('catalog');
  const [pickerGroup, setPickerGroup] = useState<string>('');
  const [pickerPageId, setPickerPageId] = useState<string>('');
  const [pickerPageFilter, setPickerPageFilter] = useState<string>('');
  const [statSearch, setStatSearch] = useState('');
  const [popupPages, setPopupPages] = useState<PopupStatPageDto[]>([]);
  const [popupStats, setPopupStats] = useState<PopupStatItemDto[]>([]);
  const [popupTotalStats, setPopupTotalStats] = useState<number>(0);
  const [popupTotalMatching, setPopupTotalMatching] = useState<number>(0);
  const [popupStatsLoading, setPopupStatsLoading] = useState(false);

  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [evalMs, setEvalMs] = useState<number | null>(null);
  const [matrix, setMatrix] = useState<ResearchComparePayloadDto | null>(null);
  const [lastRunKey, setLastRunKey] = useState<string | null>(null);
  const [savedMeta, setSavedMeta] = useState<{
    runId?: number | null;
    title?: string;
    createdAt?: number;
    dbSig?: string | null;
    isStale?: boolean;
  } | null>(null);
  const [saveRunModalOpen, setSaveRunModalOpen] = useState(false);
  const [saveRunTitle, setSaveRunTitle] = useState('');
  const [saveRunFolder, setSaveRunFolder] = useState('');
  const [inspectedCell, setInspectedCell] = useState<{
    cellKey: string;
    statId: string;
    statTitle: string;
    subjectLabel: string;
    popupId: number | null;
    subject: SubjectSpec;
    filter: FilterSpec | null;
    initialHandSet: HandSet;
  } | null>(null);

  const runAbortRef = useRef<AbortController | null>(null);
  const saveAbortRef = useRef<AbortController | null>(null);
  const popupStatsAbortRef = useRef<AbortController | null>(null);
  const evaluatedSpecsRef = useRef<Record<string, SubjectSpec>>({});
  const evaluatedStatPopupsRef = useRef<Record<string, number | null>>({});
  const evaluatedFilterRef = useRef<FilterSpec | null>(null);
  const hasEvaluatedFilterRef = useRef<boolean>(false);
  const resultDbSigRef = useRef<string | null>(null);
  const resultDbUuidRef = useRef<string | null>(null);
  const userStartedRunRef = useRef<boolean>(false);

  const hydrateFromRun = useCallback((detail: ResearchRunDetail) => {
    const rawPayload = detail.payload as unknown as ResearchComparePayloadDto | null;
    if (
      !rawPayload ||
      !Array.isArray(rawPayload.subjects) ||
      !Array.isArray(rawPayload.rows)
    ) {
      return false;
    }
    userStartedRunRef.current = true;
    const params = (detail.params ?? {}) as Record<string, unknown>;
    const restoredSubjects: MatrixSubject[] = [];
    const paramSubjs = Array.isArray(params.subjects) ? params.subjects : [];
    for (const s of paramSubjs) {
      if (!s || typeof s !== 'object') continue;
      const obj = s as { id?: unknown; label?: unknown; spec?: SubjectSpec };
      if (typeof obj.id !== 'string' || !obj.spec || typeof obj.spec !== 'object') continue;
      const kindTag: MatrixSubject['kindTag'] =
        obj.spec.kind === 'all'
          ? 'Пул'
          : obj.spec.kind === 'cohort'
            ? 'Когорта'
            : obj.spec.kind === 'alias'
              ? 'Алиас'
              : 'Игрок';
      restoredSubjects.push({
        id: obj.id,
        label: typeof obj.label === 'string' && obj.label.trim() ? obj.label : obj.id,
        kindTag,
        spec: obj.spec,
      });
    }
    if (restoredSubjects.length > 0) {
      setSubjects(restoredSubjects);
    }

    const specMap: Record<string, SubjectSpec> = {};
    for (const s of restoredSubjects) {
      specMap[s.id] = s.spec;
    }
    evaluatedSpecsRef.current = specMap;

    const paramStats = Array.isArray(params.stats) ? params.stats : [];
    const statPopupMap: Record<string, number | null> = {};
    if (paramStats.length > 0) {
      const nextStats: SelectedCustomStat[] = [];
      for (const st of paramStats) {
        if (!st || typeof st !== 'object') continue;
        const obj = st as { stat_id?: unknown; label?: unknown; popup_id?: unknown };
        if (typeof obj.stat_id !== 'string' || !obj.stat_id) continue;
        const pid = typeof obj.popup_id === 'number' ? obj.popup_id : null;
        statPopupMap[obj.stat_id] = pid;
        nextStats.push({
          stat_id: obj.stat_id,
          label: typeof obj.label === 'string' && obj.label.trim() ? obj.label : obj.stat_id,
          popup_id: pid,
        });
      }
      if (nextStats.length > 0) {
        setCustomStats(nextStats);
        setPreset('custom');
        setActiveMatrixPresetId(null);
      }
    } else {
      for (const row of rawPayload.rows) {
        statPopupMap[row.stat_id] = null;
      }
    }
    evaluatedStatPopupsRef.current = statPopupMap;
    evaluatedFilterRef.current =
      params.filter && typeof params.filter === 'object'
        ? (params.filter as FilterSpec)
        : null;
    hasEvaluatedFilterRef.current = true;

    if (typeof params.reference_subject_id === 'string' && params.reference_subject_id) {
      setRefSubjectId(params.reference_subject_id);
    } else if (rawPayload.reference_subject_id) {
      setRefSubjectId(rawPayload.reference_subject_id);
    }
    if (typeof params.transposed === 'boolean') {
      setTransposed(params.transposed);
    }
    const dbSig =
      detail.db_snapshot_sig ??
      (typeof params.db_snapshot_sig === 'string' ? params.db_snapshot_sig : null);
    const dbUuid =
      detail.db_uuid ??
      (typeof params.db_uuid === 'string' ? params.db_uuid : null);
    resultDbSigRef.current = dbSig;
    resultDbUuidRef.current = dbUuid;
    setMatrix(rawPayload);
    setEvalMs(typeof params.eval_ms === 'number' ? params.eval_ms : null);
    setLastRunKey(null);
    setSavedMeta({
      runId: detail.run_id,
      title: detail.title,
      createdAt: detail.created_at,
      dbSig,
      isStale: detail.is_stale,
    });
    return true;
  }, []);

  useEffect(() => {
    if (!loadedRun || loadedRun.kind !== 'subjects_compare') return;
    hydrateFromRun(loadedRun);
    onConsumedLoadedRun?.();
  }, [loadedRun, hydrateFromRun, onConsumedLoadedRun]);

  // Abort any in-flight matrix run or save on unmount
  useEffect(() => {
    return () => {
      runAbortRef.current?.abort();
      saveAbortRef.current?.abort();
      popupStatsAbortRef.current?.abort();
    };
  }, []);

  // Single top-layer Escape closes open Cell Inspector Drawer
  useEffect(() => {
    if (!visible || !inspectedCell) return;
    return registerEscapeHandler(() => setInspectedCell(null));
  }, [visible, inspectedCell]);

  // Close "+ Добавить" popover on outside click or single top-layer Escape
  useEffect(() => {
    if (!visible || !addOpen) return;
    const onDown = (e: MouseEvent) => {
      if ((e.target as HTMLElement | null)?.closest('.pd-select-menu')) return;
      if (addPopoverRef.current && !addPopoverRef.current.contains(e.target as Node)) {
        setAddOpen(false);
      }
    };
    document.addEventListener('mousedown', onDown);
    const unregEsc = registerEscapeHandler(() => setAddOpen(false));
    return () => {
      document.removeEventListener('mousedown', onDown);
      unregEsc();
    };
  }, [visible, addOpen]);

  // Close "Save Template" popover on outside click or Escape
  useEffect(() => {
    if (!visible || !saveTplOpen) return;
    const onDown = (e: MouseEvent) => {
      if (saveTplPopoverRef.current && !saveTplPopoverRef.current.contains(e.target as Node)) {
        setSaveTplOpen(false);
      }
    };
    document.addEventListener('mousedown', onDown);
    const unregEsc = registerEscapeHandler(() => setSaveTplOpen(false));
    return () => {
      document.removeEventListener('mousedown', onDown);
      unregEsc();
    };
  }, [visible, saveTplOpen]);

  // Load shared Compare Matrix templates from config.sqlite (independent of active DB!)
  const loadMatrixPresets = useCallback(async () => {
    try {
      const res = await api.listResearchPresets('compare_matrix');
      setMatrixPresets(res.presets);
    } catch {
      // ignore transient error
    }
  }, []);

  useEffect(() => {
    void loadMatrixPresets();
  }, [presetsRev, loadMatrixPresets]);

  // Bootstrap subjects + stat catalog whenever active DB changes (NEVER auto-scans the DB!)
  useEffect(() => {
    let cancelled = false;
    runAbortRef.current?.abort();
    runAbortRef.current = null;
    saveAbortRef.current?.abort();
    saveAbortRef.current = null;
    popupStatsAbortRef.current?.abort();
    popupStatsAbortRef.current = null;
    evaluatedSpecsRef.current = {};
    evaluatedFilterRef.current = null;
    hasEvaluatedFilterRef.current = false;
    evaluatedStatPopupsRef.current = {};
    resultDbSigRef.current = null;
    resultDbUuidRef.current = null;
    userStartedRunRef.current = false;
    setMatrix(null);
    setEvalMs(null);
    setLastRunKey(null);
    setSavedMeta(null);
    setSaveRunModalOpen(false);
    setLoading(false);
    setSaving(false);
    setInspectedCell(null);

    Promise.all([
      dbActive
        ? api.listPlayers({ limit: 80, sort: 'hands' }).catch(() => ({ players: [], total: 0 }))
        : Promise.resolve({ players: [], total: 0 }),
      api.listAliases().catch(() => ({ aliases: [], folders: [] as string[] })),
      dbActive
        ? api.listCohorts().catch(() => ({ cohorts: [] }))
        : Promise.resolve({ cohorts: [] }),
      api.getStatsCatalog().catch(() => ({ stats: [], numeric_fields: [] })),
      api.listPopups().catch(() => ({ popups: [] })),
    ]).then(([pRes, aRes, cRes, catRes, popRes]) => {
      if (cancelled) return;
      setPlayers(pRes.players);
      setTotalPlayersInDb(pRes.total);
      setPlayerSearchTotal(pRes.total);
      setPlayerSearch('');
      setPlayerRoomFilter('');
      setPlayerOffset(0);
      setAliases(aRes.aliases);
      setAliasFolders(aRes.folders ?? []);
      setCohorts(cRes.cohorts);
      setCatalog(catRes.stats);
      setPopups(popRes.popups);

      const defaults: MatrixSubject[] = [
        { id: 'pool', label: 'Вся база (пул)', kindTag: 'Пул', spec: { kind: 'all' } },
      ];
      for (const c of cRes.cohorts.slice(0, 2)) {
        defaults.push({
          id: `cohort_${c.cohort_id}`,
          label: c.name,
          kindTag: 'Когорта',
          spec: { kind: 'cohort', cohort_id: c.cohort_id },
        });
      }
      for (const a of aRes.aliases.slice(0, 1)) {
        if (defaults.length < 4) {
          defaults.push({
            id: `alias_${a.alias_id}`,
            label: a.name,
            kindTag: 'Алиас',
            spec: { kind: 'alias', alias_id: a.alias_id },
          });
        }
      }
      for (const p of pRes.players.slice(0, 3)) {
        if (defaults.length < 4) {
          defaults.push({
            id: `player_${p.player_id}`,
            label: p.room ? `${p.name} (${roomLabel(p.room)})` : p.name,
            kindTag: 'Игрок',
            spec: { kind: 'player', player_id: p.player_id },
          });
        }
      }
      if (!userStartedRunRef.current) {
        setSubjects(defaults);
        setRefSubjectId('pool');
      }
      if (dbActive && !userStartedRunRef.current) {
        api
          .listResearch({ kind: 'subjects_compare', limit: 1 })
          .then((listRes) => {
            if (cancelled || userStartedRunRef.current || listRes.runs.length === 0) return;
            return api.getResearchRun(listRes.runs[0].run_id, listRes.current_db_uuid).then((detail) => {
              if (cancelled || userStartedRunRef.current) return;
              hydrateFromRun(detail);
            });
          })
          .catch(() => {
            // ignore transient snapshot restore errors
          });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [stableDb, dbActive]);

  const loadMorePlayersAbortRef = useRef<AbortController | null>(null);

  // Keep aliases & cohorts fresh whenever subjects are edited in SubjectPicker / Databases / AliasEditor
  useEffect(() => {
    if (subjectsRev === 0) return;
    let cancelled = false;
    Promise.all([
      api.listAliases().catch(() => ({ aliases: [], folders: [] as string[] })),
      dbActive
        ? api.listCohorts().catch(() => ({ cohorts: [] }))
        : Promise.resolve({ cohorts: [] }),
    ]).then(([aRes, cRes]) => {
      if (cancelled) return;
      setAliases(aRes.aliases);
      setAliasFolders(aRes.folders ?? []);
      setCohorts(cRes.cohorts);
    });
    return () => {
      cancelled = true;
    };
  }, [subjectsRev, dbKey, dbActive]);

  // Live server-side player search across ALL players in the database (fixes top-150 cap!)
  useEffect(() => {
    if (!addOpen || addTab !== 'players') return;
    loadMorePlayersAbortRef.current?.abort();
    setPlayersLoadingMore(false);
    const ac = new AbortController();
    const id = window.setTimeout(() => {
      setPlayersLoading(true);
      setPlayerOffset(0);
      api
        .listPlayers(
          {
            q: playerSearch.trim() || undefined,
            room: playerRoomFilter || undefined,
            limit: 80,
            offset: 0,
            sort: 'hands',
          },
          ac.signal
        )
        .then((res) => {
          if (ac.signal.aborted) return;
          setPlayers(res.players);
          setPlayerSearchTotal(res.total);
          if (!playerSearch.trim() && !playerRoomFilter) {
            setTotalPlayersInDb(res.total);
          }
        })
        .catch(() => {
          if (!ac.signal.aborted) {
            setPlayers([]);
            setPlayerSearchTotal(0);
          }
        })
        .finally(() => {
          if (!ac.signal.aborted) setPlayersLoading(false);
        });
    }, 150);
    return () => {
      window.clearTimeout(id);
      ac.abort();
      loadMorePlayersAbortRef.current?.abort();
    };
  }, [addOpen, addTab, dbKey, playerSearch, playerRoomFilter]);

  const handleLoadMorePlayers = async () => {
    if (playersLoadingMore || players.length >= playerSearchTotal) return;
    loadMorePlayersAbortRef.current?.abort();
    const ac = new AbortController();
    loadMorePlayersAbortRef.current = ac;
    const nextOffset = playerOffset + 80;
    setPlayersLoadingMore(true);
    try {
      const res = await api.listPlayers(
        {
          q: playerSearch.trim() || undefined,
          room: playerRoomFilter || undefined,
          limit: 80,
          offset: nextOffset,
          sort: 'hands',
        },
        ac.signal
      );
      if (ac.signal.aborted) return;
      setPlayers((prev) => {
        const seen = new Set(prev.map((p) => p.player_id));
        return [...prev, ...res.players.filter((p) => !seen.has(p.player_id))];
      });
      setPlayerSearchTotal(res.total);
      setPlayerOffset(nextOffset);
    } catch {
      // ignore transient or aborted error
    } finally {
      if (!ac.signal.aborted) setPlayersLoadingMore(false);
    }
  };

  const roomSelectOptions = useMemo(
    () => [
      { value: '', label: tr('Все румы', 'All Rooms') },
      ...ALIAS_ROOM_OPTIONS,
    ],
    [tr]
  );

  // Server-side fast search across 7k–100k+ popup stats whenever source/page/query changes in modal
  useEffect(() => {
    if (!statPickerOpen || typeof pickerSource !== 'number') return;
    popupStatsAbortRef.current?.abort();
    const ac = new AbortController();
    popupStatsAbortRef.current = ac;
    setPopupStatsLoading(true);
    const timer = window.setTimeout(() => {
      api
        .listPopupStats(
          pickerSource,
          {
            q: statSearch.trim() || undefined,
            page_id: pickerPageId || undefined,
            limit: 250,
            offset: 0,
          },
          ac.signal
        )
        .then((res) => {
          if (ac.signal.aborted) return;
          setPopupPages(res.pages);
          setPopupStats(res.stats);
          setPopupTotalStats(res.total_stats);
          setPopupTotalMatching(res.total_matching);
        })
        .catch(() => {
          // Ignore aborted / transient picker fetches
        })
        .finally(() => {
          if (!ac.signal.aborted) setPopupStatsLoading(false);
        });
    }, 90);
    return () => {
      window.clearTimeout(timer);
      ac.abort();
    };
  }, [statPickerOpen, pickerSource, pickerPageId, statSearch]);

  const activeStats: ResearchCompareStatReq[] = useMemo(() => {
    if (preset !== 'custom') return STAT_PRESETS[preset].stats;
    return customStats.map((s) => ({
      stat_id: s.stat_id,
      popup_id: s.popup_id ?? null,
      label: s.label || s.stat_id,
    }));
  }, [preset, customStats]);

  const effectiveRefId = useMemo(
    () => (subjects.some((s) => s.id === refSubjectId) ? refSubjectId : null),
    [subjects, refSubjectId]
  );

  const filterKey = useMemo(() => JSON.stringify(filter ?? null), [filter]);

  const paramsKey = useMemo(
    () =>
      JSON.stringify({
        dbKey,
        subjects: subjects.map((s) => s.id),
        stats: activeStats.map((s) => `${s.popup_id ?? 0}:${s.stat_id}`),
        ref: effectiveRefId,
        filter: filterKey,
      }),
    [dbKey, subjects, activeStats, effectiveRefId, filterKey]
  );

  const isDirty = Boolean(
    matrix &&
      lastRunKey !== null &&
      lastRunKey !== paramsKey &&
      subjects.length > 0 &&
      activeStats.length > 0
  );

  const runCompare = useCallback(async () => {
    if (subjects.length === 0 || activeStats.length === 0) return;
    userStartedRunRef.current = true;
    runAbortRef.current?.abort();
    const ac = new AbortController();
    runAbortRef.current = ac;
    setLoading(true);
    const snapSubjects = subjects.map((s) => ({ id: s.id, label: s.label, spec: s.spec }));
    const snapFilter = filter;
    const snapKey = paramsKey;
    const autoTitle = `${subjects.map((s) => s.label).slice(0, 3).join(' vs ')}${
      subjects.length > 3 ? ` (+${subjects.length - 3})` : ''
    }`;
    try {
      const res = await api.compareResearch(
        {
          title: autoTitle,
          subjects: snapSubjects,
          stats: activeStats,
          reference_subject_id: effectiveRefId,
          filter: snapFilter,
          max_sample_hands: 25,
          transposed,
          save: true,
        },
        ac.signal
      );
      if (ac.signal.aborted) return;
      const specMap: Record<string, SubjectSpec> = {};
      for (const s of snapSubjects) {
        specMap[s.id] = s.spec;
      }
      const statPopupMap: Record<string, number | null> = {};
      for (const st of activeStats) {
        statPopupMap[st.stat_id] = st.popup_id ?? null;
      }
      evaluatedSpecsRef.current = specMap;
      evaluatedStatPopupsRef.current = statPopupMap;
      evaluatedFilterRef.current = snapFilter;
      hasEvaluatedFilterRef.current = true;
      resultDbSigRef.current = res.db_snapshot_sig ?? null;
      resultDbUuidRef.current = res.db_uuid ?? null;
      setMatrix(res.payload);
      setEvalMs(res.eval_ms);
      setLastRunKey(snapKey);
      setSavedMeta({
        runId: res.saved_run_id ?? null,
        title: autoTitle,
        createdAt: Math.floor(Date.now() / 1000),
        dbSig: res.db_snapshot_sig ?? null,
        isStale: false,
      });
      if (res.saved_run_id != null) {
        onSavedRun?.(res.saved_run_id);
      }
    } catch (err: unknown) {
      if (ac.signal.aborted) return;
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Ошибка расчёта матрицы сравнения', 'Failed to compute comparison matrix')
      );
    } finally {
      if (runAbortRef.current === ac) {
        runAbortRef.current = null;
        setLoading(false);
      }
    }
  }, [subjects, activeStats, effectiveRefId, filter, paramsKey, transposed, onSavedRun, onNotify, tr]);

  const addSubject = useCallback((item: MatrixSubject) => {
    setSubjects((prev) => {
      if (prev.some((s) => s.id === item.id)) return prev;
      return [...prev, item];
    });
  }, []);

  const removeSubject = useCallback((id: string) => {
    setSubjects((prev) => prev.filter((s) => s.id !== id));
  }, []);

  const applyMatrixPreset = (p: ResearchPresetDto) => {
    const rawStats = Array.isArray(p.params?.stats) ? p.params.stats : [];
    const parsed: SelectedCustomStat[] = rawStats
      .filter((x): x is Record<string, unknown> => Boolean(x && typeof x === 'object' && typeof (x as Record<string, unknown>).stat_id === 'string'))
      .map((x) => ({
        stat_id: String(x.stat_id),
        label: typeof x.label === 'string' && x.label.trim() ? x.label : String(x.stat_id),
        popup_id: typeof x.popup_id === 'number' ? x.popup_id : null,
        source_name: typeof x.source_name === 'string' ? x.source_name : undefined,
      }));
    if (parsed.length === 0) {
      onNotify('bad', tr('Шаблон не содержит статов', 'Template contains no stats'));
      return;
    }
    setCustomStats(parsed);
    setPreset('custom');
    setActiveMatrixPresetId(p.preset_id);
    if (typeof p.params?.transposed === 'boolean') {
      setTransposed(p.params.transposed);
    }
    onNotify(
      'info',
      tr(
        `Применён шаблон «${p.name}» (${parsed.length} статов) — нажмите «Рассчитать»`,
        `Applied template "${p.name}" (${parsed.length} stats) — click "Run"`
      )
    );
  };

  const handleSaveMatrixTemplate = async () => {
    const name = saveTplName.trim();
    if (!name || activeStats.length === 0) return;
    setSavingTpl(true);
    try {
      const saved = await api.saveResearchPreset({
        name,
        kind: 'compare_matrix',
        params: {
          transposed,
          stats: activeStats.map((st) => ({
            stat_id: st.stat_id,
            label: st.label || st.stat_id,
            popup_id: st.popup_id ?? null,
          })),
        },
        embed_script_code: false,
      });
      await loadMatrixPresets();
      setActiveMatrixPresetId(saved.preset_id);
      setSaveTplName('');
      setSaveTplOpen(false);
      onPresetsChanged?.();
      onNotify(
        'good',
        tr(
          `Шаблон матрицы «${saved.name}» сохранён для всех баз`,
          `Matrix template "${saved.name}" saved for all databases`
        )
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка сохранения шаблона', 'Failed to save template'));
    } finally {
      setSavingTpl(false);
    }
  };

  const handleDeleteMatrixPreset = (p: ResearchPresetDto) => {
    setConfirmDeletePreset(p);
  };

  const executeDeleteMatrixPreset = async () => {
    if (!confirmDeletePreset || deletingPreset) return;
    const p = confirmDeletePreset;
    setDeletingPreset(true);
    try {
      await api.deleteResearchPreset(p.preset_id);
      if (activeMatrixPresetId === p.preset_id) setActiveMatrixPresetId(null);
      setConfirmDeletePreset(null);
      await loadMatrixPresets();
      onPresetsChanged?.();
      onNotify('info', tr(`Шаблон «${p.name}» удалён`, `Template "${p.name}" deleted`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка удаления шаблона', 'Failed to delete template'));
    } finally {
      setDeletingPreset(false);
    }
  };

  const openSaveRunModal = () => {
    if (!matrix) return;
    const defaultTitle = `${subjects.map((s) => s.label).slice(0, 3).join(' vs ')}${
      subjects.length > 3 ? ` (+${subjects.length - 3})` : ''
    }`;
    setSaveRunTitle(savedMeta?.title?.trim() || defaultTitle);
    setSaveRunModalOpen(true);
  };

  const handleConfirmSaveRun = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!matrix || !saveRunTitle.trim()) return;
    setSaving(true);
    try {
      const snapSubjects = subjects.map((s) => ({
        id: s.id,
        label: s.label,
        spec: evaluatedSpecsRef.current[s.id] ?? s.spec,
      }));
      const saved = await api.saveResearchRun({
        title: saveRunTitle.trim(),
        kind: 'subjects_compare',
        folder: saveRunFolder.trim(),
        expected_db_uuid: resultDbUuidRef.current ?? undefined,
        params: {
          subjects: snapSubjects,
          stats: activeStats,
          subject_labels: matrix.subjects.map(([, l]) => l),
          stats_count: matrix.rows.length,
          reference_subject_id: matrix.reference_subject_id,
          filter: hasEvaluatedFilterRef.current ? evaluatedFilterRef.current : filter,
          transposed,
          eval_ms: evalMs,
          db_uuid: resultDbUuidRef.current ?? undefined,
          db_snapshot_sig: resultDbSigRef.current,
        },
        payload: matrix as unknown as Record<string, unknown>,
      });
      setSavedMeta((prev) => ({
        runId: saved.run_id,
        title: saved.title,
        createdAt: saved.created_at,
        dbSig: saved.db_snapshot_sig ?? resultDbSigRef.current,
        isStale: saved.is_stale ?? prev?.isStale ?? false,
      }));
      setSaveRunModalOpen(false);
      onNotify(
        'good',
        tr(
          `Матрица «${saved.title}» сохранена мгновенно без пересчёта`,
          `Matrix "${saved.title}" saved instantly without recomputation`
        )
      );
      onSavedRun?.(saved.run_id);
    } catch (err: unknown) {
      onNotify('bad', formatSaveResearchError(err, tr));
    } finally {
      setSaving(false);
    }
  };

  const catalogGroups = useMemo(() => {
    const map = new Map<string, number>();
    for (const s of catalog) {
      map.set(s.group, (map.get(s.group) ?? 0) + 1);
    }
    return Array.from(map.entries()).map(([name, count]) => ({ name, count }));
  }, [catalog]);

  const filteredCatalog = useMemo(() => {
    const q = statSearch.trim().toLowerCase();
    const list = catalog.filter((s) => {
      if (pickerGroup && s.group !== pickerGroup) return false;
      if (!q) return true;
      const hay = `${s.id} ${s.group} ${s.description}`.toLowerCase();
      return q.split(/\s+/).every((tok) => hay.includes(tok));
    });
    return list.slice(0, 250);
  }, [catalog, statSearch, pickerGroup]);

  const filteredPopupPages = useMemo(() => {
    const q = pickerPageFilter.trim().toLowerCase();
    if (!q) return popupPages;
    return popupPages.filter(
      (p) => p.title.toLowerCase().includes(q) || p.path.toLowerCase().includes(q)
    );
  }, [popupPages, pickerPageFilter]);

  const draftKeysSet = useMemo(
    () => new Set(draftStats.map((s) => `${s.popup_id ?? 0}:${s.stat_id}`)),
    [draftStats]
  );

  const openStatPicker = () => {
    setDraftStats(customStats);
    setStatSearch('');
    setPickerPageFilter('');
    // Default straight to first imported popup if user has popups and hasn't picked one yet
    if (pickerSource === 'catalog' && popups.length > 0 && customStats.some((s) => s.popup_id != null)) {
      const firstPid = customStats.find((s) => s.popup_id != null)?.popup_id;
      if (firstPid != null) setPickerSource(firstPid);
    }
    setStatPickerOpen(true);
  };

  const toggleDraftStat = (item: SelectedCustomStat) => {
    const key = `${item.popup_id ?? 0}:${item.stat_id}`;
    const exists = draftStats.some((x) => `${x.popup_id ?? 0}:${x.stat_id}` === key);
    if (exists) {
      setDraftStats((prev) => prev.filter((x) => `${x.popup_id ?? 0}:${x.stat_id}` !== key));
      return;
    }
    if (draftStats.length >= MAX_COMPARE_STATS) {
      onNotify(
        'info',
        tr(
          `Максимум ${MAX_COMPARE_STATS} статов в одной матрице`,
          `Maximum ${MAX_COMPARE_STATS} stats per matrix`
        )
      );
      return;
    }
    setDraftStats((prev) => [...prev, item]);
  };

  const addVisiblePickerStats = () => {
    const sourceName =
      typeof pickerSource === 'number'
        ? popups.find((p) => p.popup_id === pickerSource)?.name ?? `Popup #${pickerSource}`
        : tr('Каталог', 'Catalog');
    const candidates: SelectedCustomStat[] =
      typeof pickerSource === 'number'
        ? popupStats.map((st) => ({
            stat_id: st.stat_id,
            label: st.label,
            popup_id: pickerSource,
            source_name: sourceName,
          }))
        : filteredCatalog.map((st) => ({
            stat_id: st.id,
            label: st.id,
            popup_id: null,
            source_name: sourceName,
          }));

    setDraftStats((prev) => {
      const seen = new Set(prev.map((x) => `${x.popup_id ?? 0}:${x.stat_id}`));
      const next = [...prev];
      for (const c of candidates) {
        if (next.length >= MAX_COMPARE_STATS) break;
        const k = `${c.popup_id ?? 0}:${c.stat_id}`;
        if (!seen.has(k)) {
          seen.add(k);
          next.push(c);
        }
      }
      return next;
    });
  };

  const handleCellClick = useCallback(
    (
      subjectId: string,
      statId: string,
      cell: ResearchCompareCellDto | undefined,
      label: string,
      subjLabel?: string
    ) => {
      if (!cell || cell.opps <= 0) {
        onNotify(
          'info',
          tr(`Для ячейки «${label}» нет выборки`, `No sample for "${label}"`)
        );
        return;
      }

      const subjectSpec =
        evaluatedSpecsRef.current[subjectId] ??
        subjects.find((s) => s.id === subjectId)?.spec;
      if (!subjectSpec) {
        const existingUids = cell.sample_hand_uids ?? [];
        if (existingUids.length > 0) {
          onOpenHand(existingUids[0], existingUids);
          return;
        }
        onNotify(
          'bad',
          tr(
            `Не удалось определить субъект для «${label}»`,
            `Could not resolve subject for "${label}"`
          )
        );
        return;
      }

      const useFilter = hasEvaluatedFilterRef.current ? evaluatedFilterRef.current : filter;
      const popupIdForStat = evaluatedStatPopupsRef.current[statId] ?? null;
      const initialHandSet: HandSet = cell.actions > 0 ? 'action' : 'opportunity';
      const cellKey = `${subjectId}:${statId}`;
      const resolvedSubjectLabel =
        subjLabel?.trim() ||
        subjects.find((s) => s.id === subjectId)?.label ||
        label;
      setInspectedCell({
        cellKey,
        statId,
        statTitle: label,
        subjectLabel: resolvedSubjectLabel,
        popupId: popupIdForStat,
        subject: subjectSpec,
        filter: useFilter,
        initialHandSet,
      });
    },
    [subjects, filter, onOpenHand, onNotify, tr]
  );

  const subjectIdsSet = useMemo(() => new Set(subjects.map((s) => s.id)), [subjects]);

  const liveRowScaleMap = useMemo(() => {
    const m = new Map<string, number>();
    if (!matrix) return m;
    for (const row of matrix.rows) {
      let mx = 10;
      for (const [sid, d] of Object.entries(row.deltas_vs_reference ?? {})) {
        if (sid === matrix.reference_subject_id) continue;
        if (d != null && Number.isFinite(d)) mx = Math.max(mx, Math.abs(d));
      }
      m.set(row.stat_id, mx);
    }
    return m;
  }, [matrix]);

  return (
    <div className="cmp-root" style={{ position: 'relative', flex: '1 1 0', minHeight: 0, display: 'flex', flexDirection: 'column', gap: 10 }}>
      {/* Clean 2-Row Builder Bar: Subjects + Stat Presets + Orientation + Save */}
      <div className="pd-panel cmp-builder-bar">
        {/* Row 1: Active Subjects Chips + "+ Add" Popover */}
        <div className="cmp-subjects-row">
          <span className="cmp-bar-label">{tr('Субъекты:', 'Subjects:')}</span>
          <div className="cmp-chips">
            {subjects.map((s) => {
              const isRef = refSubjectId === s.id;
              const displayName = s.id === 'pool' ? tr('Вся база (пул)', 'All Hands (Pool)') : s.label;
              const kindLocalized =
                s.kindTag === 'Пул'
                  ? tr('Пул', 'Pool')
                  : s.kindTag === 'Когорта'
                    ? tr('Когорта', 'Cohort')
                    : s.kindTag === 'Алиас'
                      ? tr('Алиас', 'Alias')
                      : tr('Игрок', 'Player');
              return (
                <div key={s.id} className={`cmp-chip ${isRef ? 'ref' : ''}`}>
                  <button
                    type="button"
                    className={`cmp-chip-star ${isRef ? 'active' : ''}`}
                    title={
                      isRef
                        ? tr('Эталон (от него считаются Δ)', 'Reference baseline (Δ computed vs this)')
                        : tr('Сделать эталоном для сравнения Δ', 'Set as reference baseline for Δ')
                    }
                    onClick={() => setRefSubjectId(isRef ? '' : s.id)}
                  >
                    <Star size={11} fill={isRef ? 'currentColor' : 'none'} />
                  </button>
                  <span className="cmp-chip-kind">{kindLocalized}</span>
                  <span className="cmp-chip-name" title={displayName}>{displayName}</span>
                  <button
                    type="button"
                    className="cmp-chip-del"
                    aria-label={tr(`Убрать ${displayName}`, `Remove ${displayName}`)}
                    onClick={() => removeSubject(s.id)}
                  >
                    <X size={11} />
                  </button>
                </div>
              );
            })}

            <div className="pd-popover-anchor" ref={addPopoverRef}>
              <button
                type="button"
                className={`pd-btn xs ${addOpen ? 'active' : 'gold'}`}
                aria-expanded={addOpen}
                onClick={() => {
                  setAddOpen((v) => {
                    const next = !v;
                    if (next) setAddGroupSearch('');
                    return next;
                  });
                }}
              >
                <Plus size={12} />
                {tr('Добавить', 'Add')}
              </button>

              {addOpen ? (
                <div
                  className="cmp-add-popover"
                  role="dialog"
                  aria-label={tr('Добавить субъект', 'Add subject')}
                  style={{ left: addPopoverLeft, right: 'auto' }}
                >
                  <div className="pd-seg" style={{ width: '100%', display: 'grid', gridTemplateColumns: '1fr 1fr' }}>
                    <button
                      type="button"
                      aria-pressed={addTab === 'groups'}
                      onClick={() => setAddTab('groups')}
                    >
                      {tr('Пул, когорты, алиасы', 'Pool, cohorts, aliases')}
                    </button>
                    <button
                      type="button"
                      aria-pressed={addTab === 'players'}
                      onClick={() => setAddTab('players')}
                    >
                      {tr('Игроки', 'Players')} ({fmtInt(totalPlayersInDb || players.length)})
                    </button>
                  </div>

                  {addTab === 'groups' ? (
                    <>
                      <div style={{ display: 'grid', gap: 6 }}>
                        <div style={{ position: 'relative', display: 'flex', alignItems: 'center' }}>
                          <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)' }} />
                          <input
                            className="pd-input"
                            style={{ width: '100%', paddingLeft: 26, paddingRight: addGroupSearch ? 24 : 8, height: 28, fontSize: 12 }}
                            value={addGroupSearch}
                            onChange={(e) => setAddGroupSearch(e.target.value)}
                            placeholder={tr('Поиск когорты или алиаса…', 'Search cohorts or aliases…')}
                            aria-label={tr('Поиск когорты или алиаса', 'Search cohorts or aliases')}
                          />
                          {addGroupSearch ? (
                            <button
                              type="button"
                              className="pd-btn xs ghost icon-only"
                              style={{ position: 'absolute', right: 3 }}
                              onClick={() => setAddGroupSearch('')}
                              aria-label={tr('Очистить поиск', 'Clear search')}
                            >
                              <X size={11} />
                            </button>
                          ) : null}
                        </div>
                        <div className="pd-seg" style={{ width: '100%', display: 'grid', gridTemplateColumns: '1fr 1fr 1fr' }}>
                          <button
                            type="button"
                            aria-pressed={addGroupFilter === 'all'}
                            onClick={() => setAddGroupFilter('all')}
                          >
                            {tr('Все', 'All')}
                          </button>
                          <button
                            type="button"
                            aria-pressed={addGroupFilter === 'cohorts'}
                            onClick={() => setAddGroupFilter('cohorts')}
                          >
                            {tr('Когорты', 'Cohorts')}
                          </button>
                          <button
                            type="button"
                            aria-pressed={addGroupFilter === 'aliases'}
                            onClick={() => setAddGroupFilter('aliases')}
                          >
                            {tr('Алиасы', 'Aliases')}
                          </button>
                        </div>
                      </div>

                      <div className="cmp-add-list">
                        <button
                          type="button"
                          className="cmp-add-item"
                          style={{ color: 'var(--accent)', fontWeight: 650 }}
                          onClick={() => {
                            setAddOpen(false);
                            setAliasEditorOpen(true);
                          }}
                        >
                          <Plus size={13} />
                          <span>{tr('Создать новый алиас…', 'Create new alias…')}</span>
                        </button>

                        <button
                          type="button"
                          className="cmp-add-item"
                          disabled={subjectIdsSet.has('pool')}
                          onClick={() => {
                            addSubject({
                              id: 'pool',
                              label: 'Вся база (пул)',
                              kindTag: 'Пул',
                              spec: { kind: 'all' },
                            });
                            setAddOpen(false);
                          }}
                        >
                          <span className="pd-badge gold" style={{ fontSize: 10 }}>{tr('Пул', 'Pool')}</span>
                          <b>{tr('Вся база (пул)', 'All Hands (Pool)')}</b>
                          {subjectIdsSet.has('pool') ? <Check size={13} style={{ marginLeft: 'auto', color: 'var(--hero)' }} /> : null}
                        </button>

                        {(() => {
                          const visCohorts =
                            addGroupFilter === 'aliases'
                              ? []
                              : cohorts.filter((c) =>
                                  matchesMultiTokenSearch(
                                    `${c.name} ${normalizeGroupPath(c.folder)}`,
                                    addGroupSearch
                                  )
                                );
                          const visAliases =
                            addGroupFilter === 'cohorts'
                              ? []
                              : aliases.filter((a) =>
                                  matchesMultiTokenSearch(
                                    `${a.name} ${normalizeGroupPath(a.folder)}`,
                                    addGroupSearch
                                  )
                                );
                          return (
                            <>
                              {visCohorts.map((c) => {
                                const cid = `cohort_${c.cohort_id}`;
                                const added = subjectIdsSet.has(cid);
                                const grp = normalizeGroupPath(c.folder);
                                return (
                                  <button
                                    key={cid}
                                    type="button"
                                    className="cmp-add-item"
                                    disabled={added}
                                    onClick={() => {
                                      addSubject({
                                        id: cid,
                                        label: c.name,
                                        kindTag: 'Когорта',
                                        spec: { kind: 'cohort', cohort_id: c.cohort_id },
                                      });
                                      setAddOpen(false);
                                    }}
                                  >
                                    <span className="pd-badge blue" style={{ fontSize: 10 }}>{tr('Когорта', 'Cohort')}</span>
                                    <span style={{ minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{c.name}</span>
                                    {grp ? (
                                      <span className="pd-badge" style={{ fontSize: 9.5, flex: 'none' }}>{grp}</span>
                                    ) : null}
                                    <span className="faint" style={{ marginLeft: 'auto', fontSize: 11, flex: 'none' }}>
                                      {added ? <Check size={13} style={{ color: 'var(--hero)' }} /> : `${fmtInt(c.member_count)} ${tr('игр.', 'pl.')}`}
                                    </span>
                                  </button>
                                );
                              })}

                              {visAliases.map((a) => {
                                const aid = `alias_${a.alias_id}`;
                                const added = subjectIdsSet.has(aid);
                                const grp = normalizeGroupPath(a.folder);
                                return (
                                  <button
                                    key={aid}
                                    type="button"
                                    className="cmp-add-item"
                                    disabled={added}
                                    onClick={() => {
                                      addSubject({
                                        id: aid,
                                        label: a.name,
                                        kindTag: 'Алиас',
                                        spec: { kind: 'alias', alias_id: a.alias_id },
                                      });
                                      setAddOpen(false);
                                    }}
                                  >
                                    <span className="pd-badge gold" style={{ fontSize: 10 }}>{tr('Алиас', 'Alias')}</span>
                                    <span style={{ minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{a.name}</span>
                                    {grp ? (
                                      <span className="pd-badge" style={{ fontSize: 9.5, flex: 'none' }}>{grp}</span>
                                    ) : null}
                                    <span className="faint num" style={{ marginLeft: 'auto', fontSize: 11, flex: 'none' }}>
                                      {added ? (
                                        <Check size={13} style={{ color: 'var(--hero)' }} />
                                      ) : a.total_hands != null && a.total_hands > 0 ? (
                                        `${a.members.length} ${tr('ник.', 'nicks')} · ${fmtInt(a.total_hands)}`
                                      ) : (
                                        `${a.members.length} ${tr('ник.', 'nicks')}`
                                      )}
                                    </span>
                                  </button>
                                );
                              })}

                              {visCohorts.length === 0 && visAliases.length === 0 ? (
                                <div className="faint" style={{ fontSize: 11.5, padding: '6px 4px' }}>
                                  {cohorts.length === 0 && aliases.length === 0
                                    ? tr(
                                        'Когорты по условиям и алиасы создаются во вкладке «Базы».',
                                        'Rule-based cohorts and aliases can be created in the "Databases" tab.'
                                      )
                                    : tr('По фильтру ничего не найдено.', 'No matching cohorts or aliases.')}
                                </div>
                              ) : null}
                            </>
                          );
                        })()}
                      </div>
                    </>
                  ) : (
                    <>
                      <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) 122px', gap: 6, alignItems: 'center' }}>
                        <div style={{ position: 'relative', display: 'flex', alignItems: 'center' }}>
                          <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)', pointerEvents: 'none' }} />
                          <input
                            className="pd-input"
                            style={{ width: '100%', paddingLeft: 28, height: 30 }}
                            value={playerSearch}
                            onChange={(e) => setPlayerSearch(e.target.value)}
                            placeholder={tr('Поиск по всей базе...', 'Search all players...')}
                            autoFocus
                          />
                        </div>
                        <PdSelect
                          size="xs"
                          ariaLabel={tr('Фильтр по руму', 'Filter by room')}
                          value={playerRoomFilter}
                          options={roomSelectOptions}
                          onChange={setPlayerRoomFilter}
                        />
                      </div>
                      <div className="cmp-add-list">
                        {playersLoading ? (
                          <div className="faint" style={{ fontSize: 12, padding: '12px 6px', textAlign: 'center' }}>
                            {tr('Поиск по базе…', 'Searching database…')}
                          </div>
                        ) : players.length === 0 ? (
                          <div className="faint" style={{ fontSize: 12, padding: '12px 6px', textAlign: 'center' }}>
                            {tr('Игроки не найдены', 'No players found')}
                          </div>
                        ) : (
                          <>
                            {players.map((p) => {
                              const pid = `player_${p.player_id}`;
                              const added = subjectIdsSet.has(pid);
                              return (
                                <button
                                  key={pid}
                                  type="button"
                                  className="cmp-add-item"
                                  disabled={added}
                                  onClick={() => {
                                    addSubject({
                                      id: pid,
                                      label: p.room ? `${p.name} (${roomLabel(p.room)})` : p.name,
                                      kindTag: 'Игрок',
                                      spec: { kind: 'player', player_id: p.player_id },
                                    });
                                    setAddOpen(false);
                                  }}
                                >
                                  <b style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                    {p.name}
                                  </b>
                                  <span className="faint" style={{ fontSize: 11, flex: 'none' }}>{roomLabel(p.room)}</span>
                                  <span className="dim num" style={{ marginLeft: 'auto', fontSize: 11.5, flex: 'none' }}>
                                    {added ? <Check size={13} style={{ color: 'var(--hero)' }} /> : fmtInt(p.hands)}
                                  </span>
                                </button>
                              );
                            })}
                            {players.length < playerSearchTotal ? (
                              <button
                                type="button"
                                className="pd-btn xs ghost"
                                style={{ width: '100%', justifyContent: 'center', marginTop: 2 }}
                                disabled={playersLoadingMore}
                                onClick={() => void handleLoadMorePlayers()}
                              >
                                {playersLoadingMore
                                  ? tr('Загрузка…', 'Loading…')
                                  : tr(
                                      `Показать ещё (${fmtInt(players.length)} / ${fmtInt(playerSearchTotal)})`,
                                      `Load more (${fmtInt(players.length)} / ${fmtInt(playerSearchTotal)})`
                                    )}
                              </button>
                            ) : null}
                          </>
                        )}
                      </div>
                    </>
                  )}
                </div>
              ) : null}
            </div>
          </div>
        </div>

        {/* Row 2: Stat Set Presets + Run + Orientation Toggle + Save Template + Save Report */}
        <div className="cmp-controls-row">
          <span className="cmp-bar-label">{tr('Статы:', 'Stats:')}</span>
          <div className="pd-seg" role="group" aria-label={tr('Набор статов', 'Stat set')}>
            {(['core', 'rfi', 'preflop', 'postflop'] as const).map((pid) => (
              <button
                key={pid}
                type="button"
                aria-pressed={preset === pid}
                onClick={() => {
                  setPreset(pid);
                  setActiveMatrixPresetId(null);
                  setStatPickerOpen(false);
                }}
              >
                {pid === 'core'
                  ? tr('База (10)', 'Core (10)')
                  : pid === 'rfi'
                    ? tr('RFI (11)', 'RFI (11)')
                    : pid === 'preflop'
                      ? tr('Префлоп (14)', 'Preflop (14)')
                      : tr('Постфлоп (15)', 'Postflop (15)')}
              </button>
            ))}
            <button
              type="button"
              aria-pressed={preset === 'custom' && activeMatrixPresetId == null}
              onClick={openStatPicker}
              title={tr(
                'Выбрать любые статы из ваших попапов H2N3 (7k–100k+ статов) или каталога',
                'Pick any stats from your imported H2N3 popups (7k–100k+ stats) or catalog'
              )}
            >
              <SlidersHorizontal size={11} style={{ marginRight: 4 }} />
              {tr('Свои / из попапов', 'Custom / Popups')} ({customStats.length})
            </button>
          </div>

          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, marginLeft: 'auto', flexWrap: 'wrap' }}>
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={loading || subjects.length === 0 || activeStats.length === 0}
              onClick={() => void runCompare()}
              title={tr('Рассчитать матрицу сравнения по выбранным параметрам', 'Run comparison matrix with selected parameters')}
            >
              <Play size={13} />
              {loading ? tr('Расчёт...', 'Running...') : tr('Рассчитать', 'Run')}
            </button>
            {loading ? (
              <button
                type="button"
                className="pd-btn sm"
                onClick={() => {
                  runAbortRef.current?.abort();
                  runAbortRef.current = null;
                  setLoading(false);
                }}
                title={tr('Отменить расчёт матрицы', 'Cancel comparison calculation')}
              >
                <X size={13} />
                {tr('Отмена', 'Cancel')}
              </button>
            ) : null}

            <button
              type="button"
              className={`pd-btn sm ${transposed ? 'active' : ''}`}
              aria-pressed={transposed}
              onClick={() => setTransposed((v) => !v)}
              title={tr('Поменять строки и столбцы местами', 'Transpose rows and columns')}
            >
              <ArrowLeftRight size={13} />
              {transposed
                ? tr('Субъекты ↓ · Статы →', 'Subjects ↓ · Stats →')
                : tr('Статы ↓ · Субъекты →', 'Stats ↓ · Subjects →')}
            </button>

            <div className="pd-popover-anchor" ref={saveTplPopoverRef}>
              <button
                type="button"
                className={`pd-btn sm ${saveTplOpen ? 'active' : ''}`}
                disabled={activeStats.length === 0}
                aria-expanded={saveTplOpen}
                onClick={() => setSaveTplOpen((v) => !v)}
                title={tr(
                  'Сохранить набор статов как шаблон',
                  'Save stat set as template'
                )}
              >
                <BookmarkPlus size={13} />
                {tr('В шаблон', 'Save Template')}
              </button>

              {saveTplOpen ? (
                <div className="cmp-add-popover cmp-tpl-popover" role="dialog" aria-label={tr('Сохранить шаблон матрицы', 'Save matrix template')}>
                  <b style={{ fontSize: 12.5 }}>{tr('Новый шаблон матрицы', 'New Matrix Template')}</b>
                  <span className="faint" style={{ fontSize: 11.5 }}>
                    {tr(
                      `Статов в наборе: ${activeStats.length}`,
                      `Stats in set: ${activeStats.length}`
                    )}
                  </span>
                  <input
                    className="pd-input"
                    style={{ width: '100%', height: 30, fontSize: 12.5 }}
                    value={saveTplName}
                    onChange={(e) => setSaveTplName(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' && saveTplName.trim()) {
                        void handleSaveMatrixTemplate();
                      }
                    }}
                    placeholder={tr('Название шаблона', 'Template name')}
                    autoFocus
                  />
                  <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 6 }}>
                    <button type="button" className="pd-btn xs ghost" onClick={() => setSaveTplOpen(false)}>
                      {tr('Отмена', 'Cancel')}
                    </button>
                    <button
                      type="button"
                      className="pd-btn xs gold"
                      disabled={savingTpl || !saveTplName.trim()}
                      onClick={() => void handleSaveMatrixTemplate()}
                    >
                      <Save size={12} />
                      {savingTpl ? tr('Сохранение...', 'Saving...') : tr('Сохранить', 'Save')}
                    </button>
                  </div>
                </div>
              ) : null}
            </div>

            <button
              type="button"
              className="pd-btn sm"
              data-testid="cmp-save-report-btn"
              disabled={saving || loading || !matrix}
              onClick={openSaveRunModal}
              title={tr('Сохранить готовый снимок в «Отчёты и скрипты» без пересчёта', 'Save computed snapshot to Reports & Scripts without recomputing')}
            >
              <Save size={13} />
              {saving ? tr('Сохранение...', 'Saving...') : tr('Сохранить отчёт', 'Save Report')}
            </button>
          </div>
        </div>

        {/* Row 3 (shown only when user has saved global matrix templates) */}
        {matrixPresets.length > 0 ? (
          <div className="cmp-controls-row cmp-templates-row" data-testid="cmp-templates-row">
            <span className="cmp-bar-label">{tr('Шаблоны', 'Templates')} ({matrixPresets.length}):</span>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flex: '1 1 260px', maxWidth: 440, minWidth: 0 }}>
              <div style={{ flex: '1 1 200px', minWidth: 0 }}>
                <PdSelect<string>
                  size="sm"
                  fullWidth
                  searchable={matrixPresets.length > 5}
                  testId="cmp-template-select"
                  ariaLabel={tr('Сохранённый шаблон матрицы', 'Saved matrix template')}
                  searchPlaceholder={tr('Поиск шаблона…', 'Search template…')}
                  value={preset === 'custom' && activeMatrixPresetId != null ? String(activeMatrixPresetId) : ''}
                  placeholder={tr('Выбрать сохранённый шаблон…', 'Select saved template…')}
                  options={[
                    { value: '', label: tr('Без шаблона (ручной выбор)', 'No template (manual)') },
                    ...matrixPresets.map((p) => {
                      const count = Array.isArray(p.params?.stats) ? p.params.stats.length : 0;
                      return {
                        value: String(p.preset_id),
                        label: `${p.name} (${count})`,
                      };
                    }),
                  ]}
                  onChange={(val) => {
                    if (!val) {
                      setActiveMatrixPresetId(null);
                      return;
                    }
                    const found = matrixPresets.find((p) => String(p.preset_id) === val);
                    if (found) applyMatrixPreset(found);
                  }}
                />
              </div>
              {preset === 'custom' && activeMatrixPresetId != null ? (() => {
                const curTpl = matrixPresets.find((p) => p.preset_id === activeMatrixPresetId);
                return curTpl ? (
                  <button
                    type="button"
                    className="pd-btn sm ghost-danger icon-only"
                    data-testid="cmp-template-delete-btn"
                    title={tr(`Удалить шаблон «${curTpl.name}»`, `Delete template "${curTpl.name}"`)}
                    aria-label={tr(`Удалить шаблон ${curTpl.name}`, `Delete template ${curTpl.name}`)}
                    onClick={() => handleDeleteMatrixPreset(curTpl)}
                  >
                    <Trash2 size={13} />
                  </button>
                ) : null;
              })() : null}
            </div>
          </div>
        ) : null}

        {/* Scalable 3-Column Stat Picker Modal (Built-in Catalog + All Imported H2N3 Popups) */}
        <Modal
          open={statPickerOpen}
          onClose={() => setStatPickerOpen(false)}
          size="xl"
          noBodyPadding
          title={tr('Выбор статов из попапов и каталога', 'Select Stats from Popups & Catalog')}
          headerExtra={
            <span className="dim num" style={{ fontSize: 12 }}>
              {tr('Выбрано:', 'Selected:')} <b>{draftStats.length}</b> / {MAX_COMPARE_STATS}
            </span>
          }
          footer={
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', width: '100%', gap: 10 }}>
              <span className="dim" style={{ fontSize: 12 }}>
                {tr(
                  'Поддерживаются встроенные, кастомные и все статы импортированных H2N3-попапов.',
                  'Supports built-in, custom, and all stats from imported H2N3 popups.'
                )}
              </span>
              <div style={{ display: 'flex', gap: 8 }}>
                <button type="button" className="pd-btn sm" onClick={() => setStatPickerOpen(false)}>
                  {tr('Отмена', 'Cancel')}
                </button>
                <button
                  type="button"
                  className="pd-btn sm gold"
                  disabled={draftStats.length === 0}
                  onClick={() => {
                    setCustomStats(draftStats);
                    setActiveMatrixPresetId(null);
                    setPreset('custom');
                    setStatPickerOpen(false);
                  }}
                >
                  {tr(`Применить (${draftStats.length})`, `Apply (${draftStats.length})`)}
                </button>
              </div>
            </div>
          }
        >
          <div className="cmp-picker-layout">
            {/* Source Bar: Built-in Catalog + Searchable Popup Selector */}
            <div className="cmp-picker-sources" data-testid="cmp-picker-sources">
              <span className="cmp-bar-label" style={{ flex: 'none' }}>
                {tr('Источник статов:', 'Stat source:')}
              </span>
              <div style={{ flex: '1 1 280px', maxWidth: 420, minWidth: 0 }}>
                <PdSelect<string>
                  size="sm"
                  fullWidth
                  searchable={popups.length > 5}
                  testId="cmp-picker-source-select"
                  ariaLabel={tr('Источник статов для матрицы', 'Stat source for matrix')}
                  searchPlaceholder={tr('Поиск попапа…', 'Search popup…')}
                  value={pickerSource === 'catalog' ? 'catalog' : String(pickerSource)}
                  options={[
                    {
                      value: 'catalog',
                      label: `${tr('Каталог и кастомные', 'Catalog & Custom')} (${catalog.length})`,
                    },
                    ...popups.map((p) => ({
                      value: String(p.popup_id),
                      label: `${p.name} (${p.page_count})`,
                    })),
                  ]}
                  onChange={(val) => {
                    if (val === 'catalog') {
                      setPickerSource('catalog');
                      setPickerGroup('');
                      setStatSearch('');
                    } else {
                      const pid = Number(val);
                      if (Number.isFinite(pid)) {
                        setPickerSource(pid);
                        setPickerPageId('');
                        setPickerPageFilter('');
                        setStatSearch('');
                        setPopupPages([]);
                        setPopupStats([]);
                        setPopupTotalStats(0);
                        setPopupTotalMatching(0);
                      }
                    }
                  }}
                />
              </div>
            </div>

            {/* 3 Columns: Pages/Groups Tree | Fast Searchable Stats | Selected Basket */}
            <div className="cmp-picker-cols">
              {/* Left Column: Groups or Popup Tabs */}
              <div className="cmp-picker-pane">
                <div className="cmp-picker-pane-head">
                  {typeof pickerSource === 'number' ? (
                    <input
                      className="pd-input"
                      style={{ width: '100%', height: 28, fontSize: 12 }}
                      value={pickerPageFilter}
                      onChange={(e) => setPickerPageFilter(e.target.value)}
                      placeholder={tr('Фильтр вкладок...', 'Filter tabs...')}
                    />
                  ) : (
                    <b style={{ fontSize: 12, color: 'var(--dim)' }}>
                      {tr('Группы каталога', 'Catalog Groups')}
                    </b>
                  )}
                </div>
                <div className="cmp-picker-pane-body">
                  {typeof pickerSource === 'number' ? (
                    <>
                      <button
                        type="button"
                        className={`cmp-picker-page-btn ${pickerPageId === '' ? 'active' : ''}`}
                        onClick={() => setPickerPageId('')}
                      >
                        <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {tr('Все вкладки попапа', 'All popup tabs')}
                        </span>
                        <span className="faint num" style={{ fontSize: 11 }}>
                          {fmtInt(popupTotalStats)}
                        </span>
                      </button>
                      {filteredPopupPages.map((pg) => (
                        <button
                          key={pg.id}
                          type="button"
                          className={`cmp-picker-page-btn ${pickerPageId === pg.id ? 'active' : ''}`}
                          title={pg.path || pg.title}
                          onClick={() => setPickerPageId(pg.id)}
                        >
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {pg.title}
                          </span>
                          <span className="faint num" style={{ fontSize: 11 }}>
                            {fmtInt(pg.stat_count)}
                          </span>
                        </button>
                      ))}
                    </>
                  ) : (
                    <>
                      <button
                        type="button"
                        className={`cmp-picker-page-btn ${pickerGroup === '' ? 'active' : ''}`}
                        onClick={() => setPickerGroup('')}
                      >
                        <span>{tr('Все группы', 'All groups')}</span>
                        <span className="faint num" style={{ fontSize: 11 }}>{catalog.length}</span>
                      </button>
                      {catalogGroups.map((g) => (
                        <button
                          key={g.name}
                          type="button"
                          className={`cmp-picker-page-btn ${pickerGroup === g.name ? 'active' : ''}`}
                          onClick={() => setPickerGroup(g.name)}
                        >
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {g.name}
                          </span>
                          <span className="faint num" style={{ fontSize: 11 }}>{g.count}</span>
                        </button>
                      ))}
                    </>
                  )}
                </div>
              </div>

              {/* Center Column: Search Input + Bulk Add + Checkbox List */}
              <div className="cmp-picker-pane">
                <div className="cmp-picker-pane-head">
                  <div style={{ position: 'relative', flex: '1 1 0', display: 'flex', alignItems: 'center' }}>
                    <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
                    <input
                      className="pd-input"
                      style={{ width: '100%', paddingLeft: 28, height: 29, fontSize: 12.5 }}
                      value={statSearch}
                      onChange={(e) => setStatSearch(e.target.value)}
                      placeholder={
                        typeof pickerSource === 'number'
                          ? tr('Поиск среди всех статов попапа (название, вкладка, ID)...', 'Search all popup stats (label, tab, ID)...')
                          : tr('Поиск по каталогу и кастомным статам...', 'Search catalog & custom stats...')
                      }
                      autoFocus
                    />
                  </div>
                  <button
                    type="button"
                    className="pd-btn xs"
                    onClick={addVisiblePickerStats}
                    title={tr('Добавить видимые статы в выбор (до 150)', 'Add visible stats to selection (up to 150)')}
                  >
                    <Plus size={12} />
                    {typeof pickerSource === 'number' && pickerPageId
                      ? tr('Всю вкладку', 'Whole tab')
                      : tr('Добавить видимые', 'Add visible')}
                  </button>
                </div>

                <div
                  style={{
                    padding: '4px 10px',
                    borderBottom: '1px solid var(--line)',
                    fontSize: 11.5,
                    color: 'var(--faint)',
                    display: 'flex',
                    justifyContent: 'space-between',
                    flex: 'none',
                  }}
                >
                  {typeof pickerSource === 'number' ? (
                    <span>
                      {popupStatsLoading
                        ? tr('Поиск статов...', 'Searching stats...')
                        : tr(
                            `Показано ${fmtInt(popupStats.length)} из ${fmtInt(popupTotalMatching)} (всего в попапе: ${fmtInt(popupTotalStats)})`,
                            `Showing ${fmtInt(popupStats.length)} of ${fmtInt(popupTotalMatching)} (${fmtInt(popupTotalStats)} total in popup)`
                          )}
                    </span>
                  ) : (
                    <span>
                      {tr(
                        `Показано ${filteredCatalog.length} из ${catalog.length}`,
                        `Showing ${filteredCatalog.length} of ${catalog.length}`
                      )}
                    </span>
                  )}
                </div>

                <div className="cmp-picker-pane-body">
                  {typeof pickerSource === 'number'
                    ? popupStats.map((st) => {
                        const key = `${pickerSource}:${st.stat_id}`;
                        const picked = draftKeysSet.has(key);
                        const sourceName =
                          popups.find((p) => p.popup_id === pickerSource)?.name ??
                          `Popup #${pickerSource}`;
                        return (
                          <button
                            key={`${st.page_id}:${st.cell_id}:${st.stat_id}`}
                            type="button"
                            className={`cmp-picker-stat-row ${picked ? 'picked' : ''}`}
                            onClick={() =>
                              toggleDraftStat({
                                stat_id: st.stat_id,
                                label: st.label,
                                popup_id: pickerSource,
                                source_name: sourceName,
                              })
                            }
                          >
                            <span className="cmp-picker-check">
                              {picked ? <Check size={11} strokeWidth={3} /> : null}
                            </span>
                            <div style={{ minWidth: 0, flex: '1 1 0' }}>
                              <div
                                style={{
                                  fontSize: 12.5,
                                  fontWeight: 600,
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {st.label}
                              </div>
                              <div
                                className="faint"
                                style={{
                                  fontSize: 11,
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {st.page_title} · <span className="mono">{st.raw_label}</span>
                              </div>
                            </div>
                            {st.kind === 'expression' ? (
                              <span className="pd-badge gold" style={{ fontSize: 9.5, flex: 'none' }}>
                                fx
                              </span>
                            ) : null}
                          </button>
                        );
                      })
                    : filteredCatalog.map((st) => {
                        const key = `0:${st.id}`;
                        const picked = draftKeysSet.has(key);
                        return (
                          <button
                            key={st.id}
                            type="button"
                            className={`cmp-picker-stat-row ${picked ? 'picked' : ''}`}
                            onClick={() =>
                              toggleDraftStat({
                                stat_id: st.id,
                                label: st.id,
                                popup_id: null,
                                source_name: tr('Каталог', 'Catalog'),
                              })
                            }
                          >
                            <span className="cmp-picker-check">
                              {picked ? <Check size={11} strokeWidth={3} /> : null}
                            </span>
                            <div style={{ minWidth: 0, flex: '1 1 0' }}>
                              <div style={{ fontSize: 12.5, fontWeight: 600 }}>
                                <span className="mono">{st.id}</span>
                              </div>
                              <div
                                className="faint"
                                style={{
                                  fontSize: 11,
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {st.group} · {st.description}
                              </div>
                            </div>
                          </button>
                        );
                      })}
                </div>
              </div>

              {/* Right Column: Selected Basket */}
              <div className="cmp-picker-pane">
                <div className="cmp-picker-pane-head" style={{ justifyContent: 'space-between' }}>
                  <b style={{ fontSize: 12, color: 'var(--text)' }}>
                    {tr('Выбранные статы', 'Selected Stats')} ({draftStats.length})
                  </b>
                  {draftStats.length > 0 ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      onClick={() => setDraftStats([])}
                    >
                      {tr('Очистить', 'Clear')}
                    </button>
                  ) : null}
                </div>
                <div className="cmp-picker-pane-body" style={{ gap: 4 }}>
                  {draftStats.map((st) => (
                    <div key={`${st.popup_id ?? 0}:${st.stat_id}`} className="cmp-picker-basket-item">
                      <div style={{ minWidth: 0, flex: '1 1 0' }}>
                        <div
                          style={{
                            fontWeight: 600,
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                          title={`${st.label} (${st.stat_id})`}
                        >
                          {st.label}
                        </div>
                        <div
                          className="faint"
                          style={{
                            fontSize: 10.5,
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {st.source_name === 'Каталог' || st.source_name === 'Catalog'
                            ? tr('Каталог', 'Catalog')
                            : st.source_name || (st.popup_id != null ? `Popup #${st.popup_id}` : tr('Каталог', 'Catalog'))}
                        </div>
                      </div>
                      <button
                        type="button"
                        className="cmp-chip-del"
                        aria-label={tr(`Убрать ${st.label}`, `Remove ${st.label}`)}
                        onClick={() => toggleDraftStat(st)}
                      >
                        <X size={12} />
                      </button>
                    </div>
                  ))}
                  {draftStats.length === 0 ? (
                    <div className="faint" style={{ fontSize: 12, padding: 10, textAlign: 'center' }}>
                      {tr('Отметьте статы в списке слева.', 'Select stats from the list on the left.')}
                    </div>
                  ) : null}
                </div>
              </div>
            </div>
          </div>
        </Modal>
      </div>

      {/* Main Live Matrix Panel */}
      <section className="pd-panel scroll-col cmp-matrix-panel" style={{ flex: '1 1 0' }}>
        <div className="pd-panel-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
            <h2 className="pd-panel-title">
              {tr('Сравнение стратегий', 'Strategy Comparison')} ({subjects.length} × {activeStats.length})
            </h2>
            {loading ? (
              <span className="pop-eval-dot" title={tr('Расчёт...', 'Evaluating...')} />
            ) : null}
          </div>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            {savedMeta ? (
              <span className="pd-badge" data-testid="cmp-saved-badge" style={{ fontSize: 11 }}>
                {tr('Сохранено', 'Saved')}
                {savedMeta.createdAt ? ` · ${fmtDateCompact(savedMeta.createdAt)}` : ''}
              </span>
            ) : null}
            {savedMeta?.isStale ? (
              <span
                className="pd-badge"
                data-testid="cmp-stale-badge"
                style={{
                  fontSize: 11,
                  borderColor: 'rgba(245, 179, 66, 0.55)',
                  color: '#f5b342',
                  background: 'rgba(245, 179, 66, 0.12)',
                }}
              >
                {tr('База обновилась', 'DB updated')}
              </span>
            ) : null}
            <span className="dim" style={{ fontSize: 11.5 }}>
              {tr('Клик по ячейке → инспектор и все раздачи · ★ эталон градиента', 'Click cell → inspector & all hands · ★ gradient baseline')}
              {evalMs != null ? ` · ${Math.round(evalMs)} ${tr('мс', 'ms')}` : ''}
            </span>
            <button
              type="button"
              className={`pd-btn xs ${showDeltas ? 'active' : 'ghost'}`}
              aria-pressed={showDeltas}
              onClick={() => setShowDeltas((v) => !v)}
              title={tr('Показывать числовые + / − отклонения рядом с цифрой', 'Show numeric +/- deltas next to values')}
            >
              <TrendingUp size={12} />
              Δ
            </button>
          </div>
        </div>

        {isDirty ? (
          <div className="cmp-stale-bar" role="status">
            <span>
              {tr('Настройки изменены — нажмите «Рассчитать»', 'Parameters changed — click "Run"')}
            </span>
          </div>
        ) : null}

        <div className="cmp-table-scroll" style={{ padding: 0, display: 'flex', flexDirection: 'column' }}>
          {subjects.length === 0 ? (
            <div className="pd-empty">
              {tr('Добавьте хотя бы одного субъекта кнопкой «+ Добавить» сверху.', 'Add at least one subject using "+ Add" above.')}
            </div>
          ) : activeStats.length === 0 ? (
            <div className="pd-empty">
              {tr('Выберите хотя бы один стат в панели сверху.', 'Select at least one stat in the bar above.')}
            </div>
          ) : !matrix ? (
            loading ? (
              <div className="pd-empty">
                {tr('Расчёт матрицы по активной базе...', 'Computing comparison matrix...')}
              </div>
            ) : (
              <div className="cmp-empty-prompt">
                <span>
                  {tr(
                    'Выберите субъектов и набор статов сверху, затем нажмите «Рассчитать» в панели инструментов.',
                    'Choose subjects and stats above, then click "Run" in the toolbar.'
                  )}
                </span>
              </div>
            )
          ) : !transposed ? (
            /* MODE A: Stats in rows ↓, Subjects in columns → */
            <table className="pd-table cmp-table">
              <colgroup>
                <col style={{ width: 224 }} />
                {matrix.subjects.map(([sid, slabel]) => {
                  const lbl = sid === 'pool' ? tr('Вся база (пул)', 'All Hands (Pool)') : slabel;
                  const estW = Math.max(128, Math.min(200, Math.round(lbl.length * 7.6 + 54)));
                  return <col key={sid} style={{ width: estW }} />;
                })}
                {matrix.subjects.length >= 3 ? <col style={{ width: 108 }} /> : null}
              </colgroup>
              <thead>
                <tr>
                  <th className="cmp-sticky-col">{tr('Стат', 'Stat')}</th>
                  {matrix.subjects.map(([sid, slabel]) => {
                    const isRef = matrix.reference_subject_id === sid;
                    return (
                      <th key={sid} className="num">
                        <div className="cmp-th-subj" title={sid === 'pool' ? tr('Вся база (пул)', 'All Hands (Pool)') : slabel}>
                          <span>{sid === 'pool' ? tr('Вся база (пул)', 'All Hands (Pool)') : slabel}</span>
                          {isRef ? (
                            <span className="pd-badge gold" style={{ fontSize: 9.5 }}>
                              {tr('Эталон', 'Ref')}
                            </span>
                          ) : null}
                        </div>
                      </th>
                    );
                  })}
                  {matrix.subjects.length >= 3 ? (
                    <th className="num" title={tr('Среднее и разброс (σ) по субъектам', 'Mean and standard deviation (σ) across subjects')}>
                      {tr('Ср.', 'Mean')} / <span className="keep-case">σ</span>
                    </th>
                  ) : null}
                </tr>
              </thead>
              <tbody>
                {matrix.rows.map((row, rowIdx) => (
                  <tr key={`${row.stat_id}-${rowIdx}`}>
                    <td className="cmp-sticky-col" style={{ fontWeight: 650 }} title={row.stat_id}>
                      {row.label}
                    </td>
                    {matrix.subjects.map(([sid, slabel]) => {
                      const cell = row.by_subject[sid];
                      const delta = row.deltas_vs_reference[sid];
                      const isRef = matrix.reference_subject_id === sid;
                      const canOpen = Boolean(cell && cell.opps > 0);
                      const isSelected = inspectedCell?.cellKey === `${sid}:${row.stat_id}`;
                      const lowN = cell != null && cell.opps > 0 && cell.opps < 15;
                      const dispSubj = sid === 'pool' ? tr('Вся база (пул)', 'All Hands (Pool)') : slabel;
                      const bg = !isRef && !lowN ? deltaHeatStyle(delta, liveRowScaleMap.get(row.stat_id) ?? 16) : undefined;
                      return (
                        <td
                          key={sid}
                          className={`num cmp-cell ${canOpen ? 'clickable' : ''} ${isSelected ? 'selected' : ''}`}
                          style={{ ...bg, opacity: lowN ? 0.56 : 1 }}
                          title={
                            canOpen && cell
                              ? `${row.label} · ${dispSubj}: ${cell.display}${!isRef && delta != null ? ` (Δ ${fmtSigned(delta, 1)})` : ''} · ${cell.actions}/${cell.opps} · EV ${fmtSignedBb(cell.ev_from_node_bb_mean, 2)}`
                              : `${row.label} · ${dispSubj}: ${tr('нет выборки', 'no sample')}`
                          }
                          onClick={() => handleCellClick(sid, row.stat_id, cell, `${row.label} · ${dispSubj}`, dispSubj)}
                        >
                          <div className="cmp-cell-main">
                            <span className={cell?.value == null ? 'no-data' : 'cmp-cell-val'}>
                              {stripPct(cell?.display)}
                            </span>
                            {showDeltas && !isRef && delta != null ? (
                              <span
                                className="cmp-cell-delta"
                                style={{ color: delta >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                              >
                                {fmtSigned(delta, 1)}
                              </span>
                            ) : null}
                          </div>
                          {cell && cell.opps > 0 ? (
                            <div className="cmp-cell-n">{fmtInt(cell.opps)}</div>
                          ) : null}
                        </td>
                      );
                    })}
                    {matrix.subjects.length >= 3 ? (
                      <td className="num dim">
                        {row.summary.mean != null ? (
                          <>
                            <span style={{ color: 'var(--text)', fontWeight: 600 }}>
                              {fmtNum(row.summary.mean, 1)}
                            </span>
                            <div className="cmp-cell-n">σ={fmtNum(row.summary.std_dev, 1)}</div>
                          </>
                        ) : (
                          '--'
                        )}
                      </td>
                    ) : null}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            /* MODE B (Transposed): Subjects in rows ↓, Stats in columns → */
            <table className="pd-table cmp-table">
              <colgroup>
                <col style={{ width: 210 }} />
                {matrix.rows.map((row, rowIdx) => {
                  const estW = Math.max(92, Math.min(160, Math.round(row.label.length * 7.2 + 30)));
                  return <col key={`${row.stat_id}-${rowIdx}`} style={{ width: estW }} />;
                })}
              </colgroup>
              <thead>
                <tr>
                  <th className="cmp-sticky-col">{tr('Субъект', 'Subject')}</th>
                  {matrix.rows.map((row, rowIdx) => (
                    <th key={`${row.stat_id}-${rowIdx}`} className="num" title={row.stat_id}>
                      {row.label}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {matrix.subjects.map(([sid, slabel]) => {
                  const isRef = matrix.reference_subject_id === sid;
                  const dispSubj = sid === 'pool' ? tr('Вся база (пул)', 'All Hands (Pool)') : slabel;
                  return (
                    <tr key={sid}>
                      <td className="cmp-sticky-col" style={{ fontWeight: 650, whiteSpace: 'nowrap' }} title={dispSubj}>
                        <span>{dispSubj}</span>
                        {isRef ? (
                          <span className="pd-badge gold" style={{ marginLeft: 6, fontSize: 9.5 }}>
                            {tr('Эталон', 'Ref')}
                          </span>
                        ) : null}
                      </td>
                      {matrix.rows.map((row, rowIdx) => {
                        const cell = row.by_subject[sid];
                        const delta = row.deltas_vs_reference[sid];
                        const canOpen = Boolean(cell && cell.opps > 0);
                        const isSelected = inspectedCell?.cellKey === `${sid}:${row.stat_id}`;
                        const lowN = cell != null && cell.opps > 0 && cell.opps < 15;
                        const bg = !isRef && !lowN ? deltaHeatStyle(delta, liveRowScaleMap.get(row.stat_id) ?? 16) : undefined;
                        return (
                          <td
                            key={`${row.stat_id}-${rowIdx}`}
                            className={`num cmp-cell ${canOpen ? 'clickable' : ''} ${isSelected ? 'selected' : ''}`}
                            style={{ ...bg, opacity: lowN ? 0.56 : 1 }}
                            title={
                              canOpen && cell
                                ? `${dispSubj} · ${row.label}: ${cell.display}${!isRef && delta != null ? ` (Δ ${fmtSigned(delta, 1)})` : ''} · ${cell.actions}/${cell.opps} · EV ${fmtSignedBb(cell.ev_from_node_bb_mean, 2)}`
                                : `${dispSubj} · ${row.label}: ${tr('нет выборки', 'no sample')}`
                            }
                            onClick={() => handleCellClick(sid, row.stat_id, cell, `${dispSubj} · ${row.label}`, dispSubj)}
                          >
                            <div className="cmp-cell-main">
                              <span className={cell?.value == null ? 'no-data' : 'cmp-cell-val'}>
                                {stripPct(cell?.display)}
                              </span>
                              {showDeltas && !isRef && delta != null ? (
                                <span
                                  className="cmp-cell-delta"
                                  style={{ color: delta >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                                >
                                  {fmtSigned(delta, 1)}
                                </span>
                              ) : null}
                            </div>
                            {cell && cell.opps > 0 ? (
                              <div className="cmp-cell-n">{fmtInt(cell.opps)}</div>
                            ) : null}
                          </td>
                        );
                      })}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          )}
        </div>
      </section>

      {/* Full Slide-Over Cell Inspector Overlay (sizings, 13x13, strength, Action/Miss/All, unlimited hand pagination!) */}
      {visible && inspectedCell ? (
        <>
          <div
            className="pop-inspector-backdrop"
            aria-hidden="true"
            onClick={() => setInspectedCell(null)}
          />
          <div className="pop-inspector-overlay">
            <CellInspectorDrawer
              key={inspectedCell.cellKey}
              dbKey={dbKey}
              subjectsRev={subjectsRev}
              popupId={inspectedCell.popupId}
              sizingRev={sizingRev}
              statId={inspectedCell.statId}
              statTitle={inspectedCell.statTitle}
              rawStatId={inspectedCell.statId}
              initialHandSet={inspectedCell.initialHandSet}
              subject={inspectedCell.subject}
              subjectLabel={inspectedCell.subjectLabel}
              filter={inspectedCell.filter}
              catalog={externalCatalog && externalCatalog.length > 0 ? externalCatalog : catalog}
              bulochkaStatus={IS_OFFLINE_BUILD || isOfflineEdition() ? null : bulochkaStatus}
              onSendHandsToVychitka={IS_OFFLINE_BUILD || isOfflineEdition() ? undefined : onSendHandsToVychitka}
              onOpenStudySet={onOpenStudySet}
              onNotify={onNotify}
              onClose={() => setInspectedCell(null)}
              onOpenHand={onOpenHand}
            />
          </div>
        </>
      ) : null}

      <AliasEditorModal
        open={aliasEditorOpen}
        onClose={() => setAliasEditorOpen(false)}
        dbKey={stableDb}
        dbIdentity={stableDb}
        existingFolders={aliasExistingFolders}
        allowSelectOnSave
        selectButtonLabel={tr('Создать и добавить', 'Create & Add')}
        onNotify={onNotify}
        onSaved={async (saved, selectImmediately) => {
          const aRes = await api.listAliases().catch(() => null);
          if (aRes) {
        setAliases(aRes.aliases);
        setAliasFolders(aRes.folders ?? []);
      }
          await onSubjectsChanged?.();
          if (selectImmediately) {
            addSubject({
              id: `alias_${saved.alias_id}`,
              label: saved.name,
              kindTag: 'Алиас',
              spec: { kind: 'alias', alias_id: saved.alias_id },
            });
          }
        }}
      />

      <Modal
        open={saveRunModalOpen}
        onClose={() => !saving && setSaveRunModalOpen(false)}
        title={tr('Сохранить отчёт сравнения', 'Save Comparison Report')}
      >
        <form onSubmit={(e) => void handleConfirmSaveRun(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Название', 'Title')}</span>
            <input
              className="pd-input"
              data-testid="cmp-save-title-input"
              required
              autoFocus
              value={saveRunTitle}
              onChange={(e) => setSaveRunTitle(e.target.value)}
            />
          </label>
          <label className="pots-field-col">
            <span>{tr('Папка (через /)', 'Folder (use / for nested)')}</span>
            <input
              className="pd-input"
              list="cmp-run-folders"
              value={saveRunFolder}
              onChange={(e) => setSaveRunFolder(e.target.value)}
              placeholder={tr('Корень (без папки)', 'Root (no folder)')}
            />
            <datalist id="cmp-run-folders">
              {runFolders.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={saving} onClick={() => setSaveRunModalOpen(false)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="submit"
              className="pd-btn gold"
              data-testid="cmp-save-report-confirm"
              disabled={saving || !saveRunTitle.trim()}
            >
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>

      <Modal
        open={confirmDeletePreset != null}
        onClose={() => {
          if (!deletingPreset) setConfirmDeletePreset(null);
        }}
        title={tr('Удалить шаблон матрицы?', 'Delete matrix template?')}
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm ghost"
              disabled={deletingPreset}
              onClick={() => setConfirmDeletePreset(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm danger"
              disabled={deletingPreset}
              onClick={() => void executeDeleteMatrixPreset()}
            >
              {deletingPreset ? tr('Удаляю…', 'Deleting…') : tr('Удалить', 'Delete')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {confirmDeletePreset
            ? tr(
                `Удалить шаблон матрицы «${confirmDeletePreset.name}»? Это действие нельзя отменить.`,
                `Delete matrix template "${confirmDeletePreset.name}"? This cannot be undone.`
              )
            : null}
        </p>
      </Modal>
    </div>
  );
};
