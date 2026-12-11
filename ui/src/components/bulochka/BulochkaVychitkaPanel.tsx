import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowDownUp,
  BookOpen,
  Check,
  CheckCircle2,
  ChevronDown,
  Download,
  ExternalLink,
  Filter,
  Gift,
  History,
  KeyRound,
  MessageSquare,
  RefreshCw,
  Search,
  Send,
  Sparkles,
  Star,
  Target,
  X,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaCabinetState,
  BulochkaDecisionDto,
  BulochkaStatusDto,
  BulochkaUploadRecord,
  ExportModalPreset,
  FilterSpec,
  HandDetailResponse,
  SubjectSpec,
  VychitkaMistakeCardDto,
  VychitkaPreviewResponse,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { feltVariantForFormat, fmtDateCompact, fmtInt, fmtSignedBb, formatPositionLabel } from '../../utils/format';
import { formatBadgeShort } from '../../utils/handText';
import { AnchoredPopover } from '../AnchoredPopover';
import { CardRow } from '../CardTile';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import { VisualTableReplayer } from '../hand/VisualTableReplayer';
import {
  BulochkaHandPanel,
  BulochkaMarkdown,
  ModelBarsBlock,
  buildHeroDecisionStepMap,
  bulochkaActionLabel,
  bulochkaConsensusDisplay,
  bulochkaStreetLabel,
  findDecisionForCard,
  resolveEvalSeat,
  zoneCssClass,
} from './BulochkaHandPanel';
import { BulochkaLimitBar, BulochkaQuotaNotice } from './BulochkaQuotaBar';
import { BulochkaStudySpotsPane } from './BulochkaStudySpotsPane';
import { openBulochkaTopup, recommendVychitkaTopupTab } from './bulochkaModels';

function isActiveUploadStatus(status?: string | null): boolean {
  const s = (status || '').trim().toLowerCase();
  return s === 'uploading' || s === 'queued' || s === 'running' || s === 'processing';
}

type ConfirmPeriodPreset = '7d' | '30d' | '90d' | 'all';

function buildScopedUploadFilter(
  baseFilter: FilterSpec | null,
  period: ConfirmPeriodPreset
): FilterSpec | null {
  if (period === 'all') return baseFilter;
  const days = period === '7d' ? 7 : period === '30d' ? 30 : 90;
  const minTs = Math.floor(Date.now() / 1000) - days * 86_400;
  const prevMin = baseFilter?.min_timestamp_utc ?? 0;
  return {
    ...(baseFilter ?? {}),
    min_timestamp_utc: Math.max(prevMin, minTs),
  };
}

const DEMO_MISTAKE_DECISION: BulochkaDecisionDto = {
  street: 'turn',
  pot_bb: 14.2,
  to_call_bb: 0,
  hero_action: 'check',
  models_consensus: 'raise',
  zone: '<10%',
  hero_dec_index: 2,
  hero_action_prob_avg: 0.05,
  topic: '3BP',
  decision: 'turn_barrel_ip',
  tournament_type: 'mtt',
  bounty: false,
  models: [
    { model: 'Glum', fold: 0, check: 0.04, call: 0, raise: 0.96, allin: 0, raise_size_pot: 0.66, bins: [0.06, 0.24, 0.58, 0.08] },
    { model: 'Arkadij-2y', fold: 0, check: 0.06, call: 0, raise: 0.94, allin: 0, raise_size_pot: 0.66, bins: [0.05, 0.26, 0.54, 0.09] },
    { model: 'TylerRM', fold: 0, check: 0.05, call: 0, raise: 0.95, allin: 0, raise_size_pot: 0.66, bins: [0.05, 0.22, 0.60, 0.08] },
  ],
};
const DEMO_SIZE_LO = [0.25, 0.45, 0.6, 0.85];
const DEMO_SIZE_HI = [0.45, 0.6, 0.85, 1.25];

const PREFLOP_TOPICS = new Set([
  'UO',
  'vs1R',
  'vs1R1C',
  'vs2R',
  'vs3Bet',
  'vs4bet',
  'vsSqueeze',
  'vsLimp',
]);

type VychitkaSortMode = 'date_desc' | 'date_asc' | 'severity' | 'pot_desc';
type VychitkaFormatFilter = 'all' | 'mtt' | 'cash' | 'cash_hu' | 'spin';

function mistakeFormatBucket(m: VychitkaMistakeCardDto): 'mtt' | 'cash' | 'cash_hu' | 'spin' {
  const gf = (m.game_format || m.eval?.game_format || '').toLowerCase();
  const f = (m.format || '').toLowerCase();
  if (gf === 'cash_hu' || f === 'cash_hu') return 'cash_hu';
  if (gf === 'cash' || f === 'cash' || f === 'snap_zoom') return 'cash';
  if (gf === 'spin' || f === 'blast_spin') return 'spin';
  return 'mtt';
}

function fmtMistakeDateShort(tsUtc: number, lang: 'ru' | 'en'): string {
  if (!tsUtc || tsUtc <= 0) return '';
  const d = new Date(tsUtc * 1000);
  if (Number.isNaN(d.getTime())) return '';
  return d.toLocaleDateString(lang === 'en' ? 'en-US' : 'ru-RU', {
    day: '2-digit',
    month: 'short',
  });
}

function zoneRank(z: string): number {
  if (z === '<10%') return 0;
  if (z === '10-20%') return 1;
  return 2;
}

interface BulochkaVychitkaPanelProps {
  visible?: boolean;
  dbKey: string;
  dbIdentity?: string;
  totalHands?: number;
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  bulochkaStatus: BulochkaStatusDto | null;
  pendingHandUids?: number[] | null;
  pendingSpotLabel?: string | null;
  onClearPendingHands?: () => void;
  pendingStudySetId?: string | null;
  pendingVychitkaMode?: 'mistakes' | 'study' | null;
  onConsumedPendingStudySet?: () => void;
  onBulochkaChanged: () => void;
  onSubjectsChanged?: () => void;
  onOpenSettings: () => void;
  onOpenExport?: (preset: ExportModalPreset) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function mistakeKey(m: VychitkaMistakeCardDto): string {
  return m.cabinet_hand_id ? `cab:${m.cabinet_hand_id}` : `db:${m.hand_uid}:${m.hero_player_id}`;
}

export const BulochkaVychitkaPanel: React.FC<BulochkaVychitkaPanelProps> = ({
  visible = true,
  dbKey,
  dbIdentity,
  totalHands: _totalHands = 0,
  subject,
  subjectLabel,
  filter,
  bulochkaStatus,
  pendingHandUids,
  pendingSpotLabel,
  onClearPendingHands,
  pendingStudySetId,
  pendingVychitkaMode,
  onConsumedPendingStudySet,
  onBulochkaChanged,
  onSubjectsChanged,
  onOpenSettings,
  onOpenExport,
  onNotify,
}) => {
  const { lang, tr } = useI18n();

  // Workspace mode: Mistakes (<20% leaks) vs Spot Study & Single Evals (all model actions)
  const [workspaceMode, setWorkspaceMode] = useState<'mistakes' | 'study'>(() =>
    pendingVychitkaMode === 'study' || pendingStudySetId ? 'study' : 'mistakes'
  );

  useEffect(() => {
    if (pendingVychitkaMode === 'study' || pendingStudySetId) {
      setWorkspaceMode('study');
    } else if (pendingVychitkaMode === 'mistakes') {
      setWorkspaceMode('mistakes');
    }
  }, [pendingVychitkaMode, pendingStudySetId]);

  const [hasLocalStudy, setHasLocalStudy] = useState(false);

  // Disconnected quick-link state
  const [inlineKey, setInlineKey] = useState('');
  const [connecting, setConnecting] = useState(false);
  const [startingBrowser, setStartingBrowser] = useState(false);

  // Connected Vychitka workspace state
  const [preview, setPreview] = useState<VychitkaPreviewResponse | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [uploading, setUploading] = useState(false);
  const [uploads, setUploads] = useState<BulochkaUploadRecord[]>([]);
  const [syncingId, setSyncingId] = useState<string | null>(null);
  const [cabinetState, setCabinetState] = useState<BulochkaCabinetState | null>(null);
  const [syncingCabinet, setSyncingCabinet] = useState(false);
  const [studySpotsRefreshRev, setStudySpotsRefreshRev] = useState(0);
  const browserPollRef = useRef<number | null>(null);
  const autoSyncedKeyRef = useRef<string>('');
  const [historyOpen, setHistoryOpen] = useState(false);
  const historyBtnRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    return () => {
      if (browserPollRef.current != null) {
        window.clearInterval(browserPollRef.current);
        browserPollRef.current = null;
      }
    };
  }, []);

  // Upload Confirmation Modal state (replaces unsafe 1-click upload)
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [confirmPeriod, setConfirmPeriod] = useState<ConfirmPeriodPreset>('all');
  const [confirmLimit, setConfirmLimit] = useState<number | null>(null);
  const [confirmIncludeSent, setConfirmIncludeSent] = useState(false);
  const [confirmCoachPlayer, setConfirmCoachPlayer] = useState('');
  const [confirmPreview, setConfirmPreview] = useState<VychitkaPreviewResponse | null>(null);
  const [confirmLoading, setConfirmLoading] = useState(false);

  // Locally cached mistakes (loaded ONCE per db+subject; ALL filter & sort tabs run in 0 ms in RAM!)
  const [allMistakes, setAllMistakes] = useState<VychitkaMistakeCardDto[]>([]);
  const [loadingMistakes, setLoadingMistakes] = useState(false);
  const [visibleLimit, setVisibleLimit] = useState(200);

  // Instant in-RAM filter & sort controls
  const [mistakeScope, setMistakeScope] = useState<'cabinet' | 'db'>('cabinet');
  const [formatFilter, setFormatFilter] = useState<VychitkaFormatFilter>('all');
  const [nickFilter, setNickFilter] = useState<string>('');
  const [zoneFilter, setZoneFilter] = useState<'all' | '<10%' | '10-20%'>('all');
  const [topicFilter, setTopicFilter] = useState<string>('');
  const [streetFilter, setStreetFilter] = useState<string>('');
  const [onlyUnreviewed, setOnlyUnreviewed] = useState<boolean>(false);
  const [onlyStarred, setOnlyStarred] = useState<boolean>(false);
  const [mistakeSearch, setMistakeSearch] = useState<string>('');
  const [sortMode, setSortMode] = useState<VychitkaSortMode>('date_desc');
  const [topicMenuOpen, setTopicMenuOpen] = useState(false);
  const topicBtnRef = useRef<HTMLButtonElement | null>(null);

  // Embedded table replayer + BulochkaHandPanel for selected mistake
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [selectedHand, setSelectedHand] = useState<HandDetailResponse | null>(null);
  const [loadingHand, setLoadingHand] = useState(false);
  const [stepIdx, setStepIdx] = useState(0);
  const [unitMode, setUnitMode] = useState<'bb' | 'cash'>('bb');
  const [maskNames, setMaskNames] = useState(false);

  const pollUploadsRef = useRef<number | null>(null);
  const connected = Boolean(bulochkaStatus?.connected);
  const acc = bulochkaStatus?.account ?? null;
  const trial = acc?.trial ?? null;
  const heroPid = subject.kind === 'player' ? subject.player_id : null;
  const aliasId = subject.kind === 'alias' ? subject.alias_id : null;
  const cohortId = subject.kind === 'cohort' ? subject.cohort_id : null;
  const hasPendingSpot = Boolean(pendingHandUids && pendingHandUids.length > 0);

  useEffect(() => {
    if (!visible) {
      setTopicMenuOpen(false);
      setHistoryOpen(false);
    }
  }, [visible]);

  // 1. Preview scan (ONLY runs when DB / subject / filter / pending spot changes — NEVER on filter tab clicks!)
  const loadPreview = useCallback(
    async (signal?: AbortSignal) => {
      if (!connected || !dbKey) {
        setPreview(null);
        return;
      }
      setPreview(null);
      setPreviewLoading(true);
      try {
        const res = await api.bulochkaVychitkaPreview(
          {
            subject,
            filter,
            hand_uids: hasPendingSpot ? pendingHandUids ?? undefined : undefined,
            include_already_sent: false,
            max_hands: 100_000,
          },
          signal
        );
        if (!signal?.aborted) setPreview(res);
      } catch {
        if (!signal?.aborted) setPreview(null);
      } finally {
        if (!signal?.aborted) setPreviewLoading(false);
      }
    },
    [connected, dbKey, subject, filter, hasPendingSpot, pendingHandUids]
  );

  // 2. Uploads list (ONLY runs on DB change or upload start/finish — NEVER on filter tab clicks!)
  const loadUploads = useCallback(
    async (signal?: AbortSignal) => {
      if (!dbKey) {
        setUploads([]);
        return;
      }
      try {
        const res = await api.bulochkaVychitkaUploads(signal);
        if (!signal?.aborted) setUploads(res.uploads);
      } catch {
        if (!signal?.aborted) setUploads([]);
      }
    },
    [dbKey]
  );

  const stableDb = dbIdentity ?? dbKey;
  const scopedMistakesDb = mistakeScope === 'cabinet' ? '' : dbKey;
  const scopedHeroPid = mistakeScope === 'cabinet' ? undefined : heroPid;
  const scopedAliasId = mistakeScope === 'cabinet' ? undefined : aliasId;
  const scopedCohortId = mistakeScope === 'cabinet' ? undefined : cohortId;

  // 3. Load ALL locally cached mistakes ONCE (global cabinet OR DB+subject scoped; 0 ms RAM filtering after!)
  const loadAllMistakes = useCallback(
    async (signal?: AbortSignal) => {
      if (mistakeScope === 'db' && !scopedMistakesDb) {
        setAllMistakes([]);
        return;
      }
      setLoadingMistakes(true);
      try {
        const res = await api.bulochkaVychitkaMistakes(
          mistakeScope === 'cabinet'
            ? {
                scope: 'cabinet',
                zone: '20',
                only_unreviewed: false,
                only_starred: false,
                limit: 10000,
                offset: 0,
              }
            : {
                scope: 'db',
                hero_player_id: scopedHeroPid,
                alias_id: scopedAliasId,
                cohort_id: scopedCohortId,
                zone: '20',
                only_unreviewed: false,
                only_starred: false,
                limit: 10000,
                offset: 0,
              },
          signal
        );
        if (signal?.aborted) return;
        setAllMistakes(res.items);
        setVisibleLimit(200);
      } catch {
        if (!signal?.aborted) {
          setAllMistakes([]);
        }
      } finally {
        if (!signal?.aborted) setLoadingMistakes(false);
      }
    },
    [mistakeScope, scopedMistakesDb, scopedHeroPid, scopedAliasId, scopedCohortId, connected, bulochkaStatus?.key_last4]
  );

  useEffect(() => {
    if (!visible) return;
    const ac = new AbortController();
    void loadPreview(ac.signal);
    return () => ac.abort();
  }, [visible, loadPreview]);

  useEffect(() => {
    if (!visible) return;
    const ac = new AbortController();
    void loadUploads(ac.signal);
    return () => ac.abort();
  }, [visible, loadUploads]);

  useEffect(() => {
    if (!visible) return;
    const ac = new AbortController();
    void loadAllMistakes(ac.signal);
    return () => ac.abort();
  }, [visible, loadAllMistakes]);

  useEffect(() => {
    if (connected) {
      setHasLocalStudy(false);
      return;
    }
    const ac = new AbortController();
    void (async () => {
      try {
        const res = await api.bulochkaStudySets(ac.signal);
        if (ac.signal.aborted) return;
        if ((res.sets?.length ?? 0) > 0) {
          setHasLocalStudy(true);
          return;
        }
        const singles = await api.bulochkaStudySetDetail('__single_evals__', undefined, ac.signal);
        if (!ac.signal.aborted) {
          setHasLocalStudy((singles.items?.length ?? 0) > 0);
        }
      } catch {
        // ignore offline check failure
      }
    })();
    return () => ac.abort();
  }, [connected]);

  // 4. Sync cabinet (school auto-upload + prior web uploads) globally into `bulochka_cabinet.sqlite`!
  const handleSyncCabinet = useCallback(
    async (opts?: { force?: boolean; silent?: boolean }) => {
      if (!connected) return;
      setSyncingCabinet(true);
      try {
        const res = await api.bulochkaVychitkaSyncCabinet({
          force: opts?.force ?? false,
        });
        setCabinetState(res.cabinet);
        await Promise.all([
          loadAllMistakes(),
          ...(dbKey ? [loadPreview(), loadUploads()] : []),
        ]);
        if (res.hands_imported > 0) {
          onSubjectsChanged?.();
        }
        onBulochkaChanged();
        if (!opts?.silent) {
          if (res.supports_cabinet_api) {
            const parts: string[] = [];
            const syncedCount =
              res.mistakes_matched_local > 0 ? res.mistakes_matched_local : res.mistakes_fetched;
            if (syncedCount > 0) {
              parts.push(
                tr(
                  `загружено ${fmtInt(syncedCount)} ошибок`,
                  `synced ${fmtInt(syncedCount)} mistakes`
                )
              );
            }
            if (res.hands_imported > 0) {
              parts.push(
                tr(
                  `импортировано ${fmtInt(res.hands_imported)} раздач`,
                  `imported ${fmtInt(res.hands_imported)} hands`
                )
              );
            }
            if ((res.evals_synced ?? 0) > 0) {
              parts.push(
                tr(
                  `разборов: ${fmtInt(res.evals_synced ?? 0)}`,
                  `evals: ${fmtInt(res.evals_synced ?? 0)}`
                )
              );
            }
            if ((res.study_sets_pulled ?? 0) > 0 || (res.study_sets_pushed ?? 0) > 0) {
              const pulled = res.study_sets_pulled ?? 0;
              const pushed = res.study_sets_pushed ?? 0;
              parts.push(
                tr(
                  `спот-наборы: ↓${fmtInt(pulled)} / ↑${fmtInt(pushed)}`,
                  `study sets: ↓${fmtInt(pulled)} / ↑${fmtInt(pushed)}`
                )
              );
            }
            if (res.cabinet.last_day) {
              parts.push(
                tr(
                  `кабинет покрыт по ${res.cabinet.last_day}`,
                  `cabinet covered through ${res.cabinet.last_day}`
                )
              );
            }
            setStudySpotsRefreshRev((v) => v + 1);
            onNotify(
              'good',
              parts.length > 0
                ? `${tr('Кабинет синхронизирован:', 'Cabinet synced:')} ${parts.join(' · ')}`
                : tr('Кабинет bulochka.gg актуален — новых ошибок нет.', 'bulochka.gg cabinet is up to date.')
            );
          } else {
            onNotify(
              'info',
              res.uploads_synced > 0
                ? tr(
                    `Синхронизировано загрузок: ${res.uploads_synced}.`,
                    `Synced ${res.uploads_synced} uploads.`
                  )
                : tr('Синхронизация завершена.', 'Sync complete.')
            );
          }
        }
      } catch (err: unknown) {
        if (!opts?.silent) {
          onNotify(
            'bad',
            err instanceof Error
              ? err.message
              : tr('Не удалось синхронизировать кабинет', 'Cabinet sync failed')
          );
        }
      } finally {
        setSyncingCabinet(false);
      }
    },
    [connected, dbKey, loadAllMistakes, loadPreview, loadUploads, onBulochkaChanged, onNotify, onSubjectsChanged, tr]
  );

  const handleSyncCabinetRef = useRef(handleSyncCabinet);
  handleSyncCabinetRef.current = handleSyncCabinet;

  // Load cached cabinet state & trigger 1 automatic incremental sync regardless of open DB size!
  useEffect(() => {
    if (!connected) {
      setCabinetState(null);
      return;
    }
    if (!visible) return;
    const key = bulochkaStatus?.key_last4 || 'connected';
    let cancelled = false;
    api
      .bulochkaVychitkaCabinet()
      .then((res) => {
        if (cancelled) return;
        setCabinetState(res.cabinet);
        const nowSec = Math.floor(Date.now() / 1000);
        const stale = !res.cabinet || !res.cabinet.last_synced_at || nowSec - res.cabinet.last_synced_at > 900;
        if (stale && autoSyncedKeyRef.current !== key) {
          autoSyncedKeyRef.current = key;
          void handleSyncCabinetRef.current({ force: false, silent: true });
        }
      })
      .catch(() => {
        // ignore
      });
    return () => {
      cancelled = true;
    };
  }, [visible, connected, bulochkaStatus?.key_last4]);

  useEffect(() => {
    setNickFilter('');
  }, [mistakeScope]);

  // Reset pagination cap when user changes in-RAM filters
  useEffect(() => {
    setVisibleLimit(200);
  }, [mistakeScope, formatFilter, nickFilter, zoneFilter, topicFilter, streetFilter, onlyUnreviewed, onlyStarred, mistakeSearch, sortMode]);

  const formatCounts = useMemo(() => {
    let mtt = 0;
    let cash = 0;
    let cashHu = 0;
    let spin = 0;
    for (const m of allMistakes) {
      const b = mistakeFormatBucket(m);
      if (b === 'cash_hu') cashHu += 1;
      else if (b === 'cash') cash += 1;
      else if (b === 'spin') spin += 1;
      else mtt += 1;
    }
    return {
      total: allMistakes.length,
      mtt,
      cash,
      cash_hu: cashHu,
      spin,
      hasCashOrSpin: cash > 0 || cashHu > 0 || spin > 0,
    };
  }, [allMistakes]);

  useEffect(() => {
    if (!formatCounts.hasCashOrSpin && formatFilter !== 'all') {
      setFormatFilter('all');
    } else if (
      formatFilter !== 'all' &&
      formatCounts[formatFilter] === 0
    ) {
      setFormatFilter('all');
    }
  }, [formatCounts, formatFilter]);

  const formatFilteredTotal = useMemo(() => {
    if (formatFilter === 'all') return allMistakes.length;
    let n = 0;
    for (const m of allMistakes) {
      if (mistakeFormatBucket(m) === formatFilter) n += 1;
    }
    return n;
  }, [allMistakes, formatFilter]);

  const nickOptions = useMemo(() => {
    const counts = new Map<string, number>();
    for (const m of allMistakes) {
      if (formatFilter !== 'all' && mistakeFormatBucket(m) !== formatFilter) continue;
      const nm = (m.hero_name || '').trim();
      if (!nm || nm === 'Hero') continue;
      counts.set(nm, (counts.get(nm) ?? 0) + 1);
    }
    return Array.from(counts.entries())
      .map(([nick, count]) => ({ nick, count }))
      .sort((a, b) => b.count - a.count || a.nick.localeCompare(b.nick));
  }, [allMistakes, formatFilter]);

  useEffect(() => {
    if (!nickFilter) return;
    const stillValid = nickOptions.some(
      (n) => n.nick.toLowerCase() === nickFilter.toLowerCase()
    );
    if (!stillValid) setNickFilter('');
  }, [nickOptions, nickFilter]);

  // Instant 0-ms in-RAM counts & filtering (ZERO server round-trips!)
  const zoneCounts = useMemo(() => {
    let severe = 0;
    let warn = 0;
    for (const m of allMistakes) {
      if (formatFilter !== 'all' && mistakeFormatBucket(m) !== formatFilter) continue;
      if (nickFilter && m.hero_name.toLowerCase() !== nickFilter.toLowerCase()) continue;
      if (onlyUnreviewed && m.reviewed) continue;
      if (onlyStarred && !m.starred) continue;
      if (streetFilter && m.primary_street !== streetFilter) continue;
      if (topicFilter && m.primary_topic !== topicFilter) continue;
      if (m.worst_zone === '<10%') severe += 1;
      else if (m.worst_zone === '10-20%') warn += 1;
    }
    return { all: severe + warn, severe, warn };
  }, [allMistakes, formatFilter, nickFilter, onlyUnreviewed, onlyStarred, streetFilter, topicFilter]);

  const streetCounts = useMemo(() => {
    const counts = { total: 0, preflop: 0, flop: 0, turn: 0, river: 0 };
    for (const m of allMistakes) {
      if (formatFilter !== 'all' && mistakeFormatBucket(m) !== formatFilter) continue;
      if (nickFilter && m.hero_name.toLowerCase() !== nickFilter.toLowerCase()) continue;
      if (zoneFilter !== 'all' && m.worst_zone !== zoneFilter) continue;
      if (onlyUnreviewed && m.reviewed) continue;
      if (onlyStarred && !m.starred) continue;
      if (topicFilter && m.primary_topic !== topicFilter) continue;
      counts.total += 1;
      if (m.primary_street === 'preflop') counts.preflop += 1;
      else if (m.primary_street === 'flop') counts.flop += 1;
      else if (m.primary_street === 'turn') counts.turn += 1;
      else if (m.primary_street === 'river') counts.river += 1;
    }
    return counts;
  }, [allMistakes, formatFilter, nickFilter, zoneFilter, onlyUnreviewed, onlyStarred, topicFilter]);

  const topicStats = useMemo(() => {
    const counts = new Map<string, number>();
    let total = 0;
    for (const m of allMistakes) {
      if (formatFilter !== 'all' && mistakeFormatBucket(m) !== formatFilter) continue;
      if (nickFilter && m.hero_name.toLowerCase() !== nickFilter.toLowerCase()) continue;
      if (zoneFilter !== 'all' && m.worst_zone !== zoneFilter) continue;
      if (streetFilter && m.primary_street !== streetFilter) continue;
      if (onlyUnreviewed && m.reviewed) continue;
      if (onlyStarred && !m.starred) continue;
      total += 1;
      if (m.primary_topic) {
        counts.set(m.primary_topic, (counts.get(m.primary_topic) ?? 0) + 1);
      }
    }
    const allTopics = Array.from(counts.entries())
      .map(([topic, count]) => ({ topic, count }))
      .sort((a, b) => b.count - a.count || a.topic.localeCompare(b.topic));
    const preflop = allTopics.filter((t) => PREFLOP_TOPICS.has(t.topic));
    const postflop = allTopics.filter((t) => !PREFLOP_TOPICS.has(t.topic));
    return { total, allTopics, preflop, postflop };
  }, [allMistakes, formatFilter, nickFilter, zoneFilter, streetFilter, onlyUnreviewed, onlyStarred]);

  const statusCounts = useMemo(() => {
    let unreviewed = 0;
    let starred = 0;
    for (const m of allMistakes) {
      if (formatFilter !== 'all' && mistakeFormatBucket(m) !== formatFilter) continue;
      if (nickFilter && m.hero_name.toLowerCase() !== nickFilter.toLowerCase()) continue;
      if (zoneFilter !== 'all' && m.worst_zone !== zoneFilter) continue;
      if (streetFilter && m.primary_street !== streetFilter) continue;
      if (topicFilter && m.primary_topic !== topicFilter) continue;
      if (!m.reviewed) unreviewed += 1;
      if (m.starred) starred += 1;
    }
    return { unreviewed, starred };
  }, [allMistakes, formatFilter, nickFilter, zoneFilter, streetFilter, topicFilter]);

  const filteredMistakes = useMemo(() => {
    const sq = mistakeSearch.trim().toLowerCase();
    const list = allMistakes.filter((m) => {
      if (formatFilter !== 'all' && mistakeFormatBucket(m) !== formatFilter) return false;
      if (nickFilter && m.hero_name.toLowerCase() !== nickFilter.toLowerCase()) return false;
      if (zoneFilter !== 'all' && m.worst_zone !== zoneFilter) return false;
      if (streetFilter && m.primary_street !== streetFilter) return false;
      if (topicFilter && m.primary_topic !== topicFilter) return false;
      if (onlyUnreviewed && m.reviewed) return false;
      if (onlyStarred && !m.starred) return false;
      if (sq) {
        const uidStr = String(m.hand_uid);
        const hay = [
          `#${uidStr}`,
          uidStr,
          m.hero_name,
          m.position,
          m.primary_street,
          m.primary_topic,
          m.hero_action,
          m.tournament_label ?? '',
          m.stakes ?? '',
          ...(m.hole_cards ?? []),
          ...(m.board_cards ?? []),
        ]
          .join(' ')
          .toLowerCase();
        if (!hay.includes(sq)) return false;
      }
      return true;
    });
    list.sort((a, b) => {
      if (sortMode === 'date_desc') {
        return (
          b.timestamp_utc - a.timestamp_utc ||
          a.min_hero_prob - b.min_hero_prob ||
          mistakeKey(b).localeCompare(mistakeKey(a))
        );
      }
      if (sortMode === 'date_asc') {
        return (
          a.timestamp_utc - b.timestamp_utc ||
          a.min_hero_prob - b.min_hero_prob ||
          mistakeKey(a).localeCompare(mistakeKey(b))
        );
      }
      if (sortMode === 'pot_desc') {
        const absDiff = Math.abs(b.net_bb || 0) - Math.abs(a.net_bb || 0);
        if (Math.abs(absDiff) > 1e-6) return absDiff;
        return (b.pot_bb || 0) - (a.pot_bb || 0) || b.timestamp_utc - a.timestamp_utc;
      }
      // 'severity'
      const zr = zoneRank(a.worst_zone) - zoneRank(b.worst_zone);
      if (zr !== 0) return zr;
      const pr = a.min_hero_prob - b.min_hero_prob;
      if (Math.abs(pr) > 1e-6) return pr;
      return b.timestamp_utc - a.timestamp_utc;
    });
    return list;
  }, [allMistakes, formatFilter, nickFilter, zoneFilter, streetFilter, topicFilter, onlyUnreviewed, onlyStarred, mistakeSearch, sortMode]);

  const visibleMistakes = useMemo(
    () => filteredMistakes.slice(0, visibleLimit),
    [filteredMistakes, visibleLimit]
  );

  // Keep selectedKey valid cleanly without jumping when the current hand stays visible
  const selectedMistake = useMemo(
    () => filteredMistakes.find((m) => mistakeKey(m) === selectedKey) ?? filteredMistakes[0] ?? null,
    [filteredMistakes, selectedKey]
  );

  const hasAnyActiveFilter =
    formatFilter !== 'all' ||
    Boolean(nickFilter) ||
    zoneFilter !== 'all' ||
    Boolean(streetFilter) ||
    Boolean(topicFilter) ||
    onlyUnreviewed ||
    onlyStarred ||
    Boolean(mistakeSearch.trim());

  const resetAllMistakeFilters = () => {
    setFormatFilter('all');
    setNickFilter('');
    setZoneFilter('all');
    setStreetFilter('');
    setTopicFilter('');
    setOnlyUnreviewed(false);
    setOnlyStarred(false);
    setMistakeSearch('');
  };

  // Aggregated upload state (scales cleanly from 1 to 500+ uploads!)
  const activeUploads = useMemo(
    () =>
      uploads
        .filter((u) => isActiveUploadStatus(u.status))
        .sort((a, b) => a.created_at - b.created_at || a.name.localeCompare(b.name)),
    [uploads]
  );
  const failedUploads = useMemo(
    () => uploads.filter((u) => u.status === 'error'),
    [uploads]
  );
  const orderedHistoryUploads = useMemo(
    () => [...uploads].sort((a, b) => b.created_at - a.created_at || a.name.localeCompare(b.name)),
    [uploads]
  );
  const hasActiveUploads = activeUploads.length > 0;
  const activeHandsTotal = useMemo(
    () => activeUploads.reduce((sum, u) => sum + (u.hands_sent || 0), 0),
    [activeUploads]
  );

  // Auto-poll any active uploads (uploading/queued/running/processing) so mistakes appear as soon as finished!
  const activeUploadKey = useMemo(
    () => activeUploads.map((u) => u.remote_upload_id).join(','),
    [activeUploads]
  );

  useEffect(() => {
    if (!connected || !activeUploadKey) return;
    let cancelled = false;
    const tick = async () => {
      let anyFinished = false;
      for (const rid of activeUploadKey.split(',')) {
        try {
          const upd = await api.bulochkaVychitkaSync(rid);
          if (cancelled) return;
          setUploads((prev) =>
            prev.map((u) => (u.remote_upload_id === upd.remote_upload_id ? upd : u))
          );
          if (!isActiveUploadStatus(upd.status)) {
            anyFinished = true;
          }
        } catch {
          // ignore transient poll error
        }
      }
      if (anyFinished && !cancelled) {
        void loadAllMistakes();
        void loadPreview();
        onBulochkaChanged();
      }
      if (!cancelled) {
        pollUploadsRef.current = window.setTimeout(() => void tick(), 4000);
      }
    };
    pollUploadsRef.current = window.setTimeout(() => void tick(), 3000);
    return () => {
      cancelled = true;
      if (pollUploadsRef.current != null) window.clearTimeout(pollUploadsRef.current);
    };
  }, [connected, activeUploadKey, loadAllMistakes, loadPreview, onBulochkaChanged]);

  // Live preview inside upload confirmation dialog
  useEffect(() => {
    if (!confirmOpen || !connected) return;
    const ac = new AbortController();
    setConfirmLoading(true);
    const scopedFilter = buildScopedUploadFilter(filter, confirmPeriod);
    api
      .bulochkaVychitkaPreview(
        {
          subject,
          filter: scopedFilter,
          hand_uids: hasPendingSpot ? pendingHandUids ?? undefined : undefined,
          include_already_sent: confirmIncludeSent,
          max_hands: confirmLimit ?? 100_000,
          coach_player_name: confirmCoachPlayer.trim() || null,
        },
        ac.signal
      )
      .then((res) => {
        if (!ac.signal.aborted) setConfirmPreview(res);
      })
      .catch(() => {
        if (!ac.signal.aborted) setConfirmPreview(null);
      })
      .finally(() => {
        if (!ac.signal.aborted) setConfirmLoading(false);
      });
    return () => ac.abort();
  }, [
    confirmOpen,
    connected,
    subject,
    filter,
    hasPendingSpot,
    pendingHandUids,
    confirmPeriod,
    confirmLimit,
    confirmIncludeSent,
    confirmCoachPlayer,
  ]);

  const openConfirmModal = () => {
    const hl = acc?.hands_left ?? null;
    const initCap =
      hl != null && hl > 0 && preview && preview.new_to_send > hl ? hl : null;
    setConfirmPeriod('all');
    setConfirmLimit(initCap);
    setConfirmIncludeSent(false);
    setConfirmCoachPlayer('');
    setConfirmPreview(initCap == null ? preview : null);
    setConfirmOpen(true);
  };

  // Load full HandDetail for selected mistake and auto-jump VisualTableReplayer to `hero_dec_index`!
  useEffect(() => {
    if (!selectedMistake) {
      setSelectedHand(null);
      return;
    }
    const ac = new AbortController();
    setLoadingHand(true);
    const handPromise = selectedMistake.cabinet_hand_id
      ? api.bulochkaCabinetHand(selectedMistake.cabinet_hand_id, ac.signal)
      : api.getHand(
          selectedMistake.hand_uid,
          selectedMistake.hero_player_id || heroPid,
          ac.signal,
          scopedAliasId ?? null
        );
    handPromise
      .then((h) => {
        if (ac.signal.aborted) return;
        setSelectedHand(h);
        const stepMap = buildHeroDecisionStepMap(
          h,
          resolveEvalSeat(h, selectedMistake.hero_name, null)
        );
        const targetIdx =
          selectedMistake.hero_dec_index < stepMap.length
            ? stepMap[selectedMistake.hero_dec_index]
            : Math.max(0, h.steps.length - 1);
        setStepIdx(targetIdx);
      })
      .catch(() => {
        if (!ac.signal.aborted) setSelectedHand(null);
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoadingHand(false);
      });
    return () => ac.abort();
  }, [
    selectedMistake?.cabinet_hand_id,
    selectedMistake?.hand_uid,
    selectedMistake?.hero_player_id,
    selectedMistake?.hero_name,
    selectedMistake?.hero_dec_index,
    heroPid,
    scopedAliasId,
  ]);

  const handleStartUpload = async () => {
    setUploading(true);
    try {
      const scopedFilter = buildScopedUploadFilter(filter, confirmPeriod);
      const res = await api.bulochkaVychitkaStart({
        subject,
        filter: scopedFilter,
        hand_uids: hasPendingSpot ? pendingHandUids ?? undefined : undefined,
        include_already_sent: confirmIncludeSent,
        max_hands: confirmLimit ?? 100_000,
        upload_name: hasPendingSpot && pendingSpotLabel ? `H2N5: ${pendingSpotLabel}` : undefined,
        coach_player_name: confirmCoachPlayer.trim() || null,
      });
      setConfirmOpen(false);
      onNotify(
        'good',
        tr(
          `Отправлено ${fmtInt(res.hands_sent_total)} раздач в Вычитку.`,
          `Uploaded ${fmtInt(res.hands_sent_total)} hands to Vychitka.`
        )
      );
      if (hasPendingSpot) onClearPendingHands?.();
      await loadUploads();
      await loadPreview();
      onBulochkaChanged();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось отправить раздачи', 'Upload failed'));
      void loadUploads();
      void loadPreview();
    } finally {
      setUploading(false);
    }
  };

  const handleRefreshActiveUploads = async () => {
    const targets = activeUploads.length > 0 ? activeUploads : failedUploads;
    if (targets.length === 0) return;
    setSyncingId('batch');
    try {
      let anyDone = false;
      for (const u of targets) {
        const upd = await api.bulochkaVychitkaSync(u.remote_upload_id);
        setUploads((prev) => prev.map((x) => (x.remote_upload_id === upd.remote_upload_id ? upd : x)));
        if (upd.status === 'done') anyDone = true;
      }
      if (anyDone) {
        await loadAllMistakes();
        await loadPreview();
        onBulochkaChanged();
        onNotify('good', tr('Статус обновлён.', 'Status refreshed.'));
      } else {
        onNotify('info', tr('Вычитка ещё идёт.', 'Still processing.'));
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка проверки статуса', 'Status check failed'));
    } finally {
      setSyncingId(null);
    }
  };

  const handleSyncOne = async (rid: string) => {
    setSyncingId(rid);
    try {
      const upd = await api.bulochkaVychitkaSync(rid);
      setUploads((prev) => prev.map((u) => (u.remote_upload_id === rid ? upd : u)));
      await loadAllMistakes();
      await loadPreview();
      onBulochkaChanged();
      onNotify(
        'info',
        tr(
          `Статус: ${upd.status === 'done' ? 'готово' : upd.status} · ошибок: ${fmtInt(upd.mistakes_count)}`,
          `Status: ${upd.status} · mistakes: ${fmtInt(upd.mistakes_count)}`
        )
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка обновления статуса', 'Status update failed'));
    } finally {
      setSyncingId(null);
    }
  };

  const handleMarkMetaOptimistic = useCallback(
    (
      handUid: number,
      patch: { reviewed?: boolean; starred?: boolean },
      cabinetHandId?: string | null
    ) => {
      setAllMistakes((prev) =>
        prev.map((m) => {
          const match = cabinetHandId
            ? m.cabinet_hand_id === cabinetHandId
            : m.hand_uid === handUid;
          return match
            ? {
                ...m,
                reviewed: patch.reviewed ?? m.reviewed,
                starred: patch.starred ?? m.starred,
              }
            : m;
        })
      );
    },
    []
  );

  const handleConnectInline = async () => {
    const k = inlineKey.trim();
    if (!k) return;
    setConnecting(true);
    try {
      await api.bulochkaConnect({ api_key: k });
      setInlineKey('');
      onBulochkaChanged();
      onNotify('good', tr('Bulochka.gg подключена!', 'Bulochka.gg connected!'));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось подключить ключ', 'Failed to connect key'));
    } finally {
      setConnecting(false);
    }
  };

  const handleBrowserConnect = async () => {
    setStartingBrowser(true);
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
      if (browserPollRef.current != null) {
        window.clearInterval(browserPollRef.current);
      }
      let tries = 0;
      let pollBusy = false;
      browserPollRef.current = window.setInterval(async () => {
        if (pollBusy) return;
        pollBusy = true;
        try {
          tries += 1;
          if (tries > 45) {
            if (browserPollRef.current != null) {
              window.clearInterval(browserPollRef.current);
              browserPollRef.current = null;
            }
            return;
          }
          try {
            const st = await api.bulochkaStatus(true);
            if (st.connected) {
              if (browserPollRef.current != null) {
                window.clearInterval(browserPollRef.current);
                browserPollRef.current = null;
              }
              onBulochkaChanged();
              onNotify('good', tr('Bulochka.gg подключена!', 'Bulochka.gg connected!'));
            }
          } catch {
            // ignore
          }
        } finally {
          pollBusy = false;
        }
      }, 2500);
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка запуска входа', 'Browser connect failed'));
    } finally {
      setStartingBrowser(false);
    }
  };

  // Disconnected Showcase (zero clutter, shows exact real capabilities & reward ladder)
  const disconnectedShowcase = (
    <div className="vy-showcase">
        <div className="vy-showcase-inner">
          <div className="vy-hero-card">
            <div style={{ display: 'grid', gap: 11, alignContent: 'start' }}>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <span className="bul-brand-pill">
                  <Sparkles size={11} />
                  Bulochka.gg · {tr('Вычитка', 'Vychitka')}
                </span>
                <span className="pd-badge">{tr("NL Hold'em (MTT и кеш 2–6max)", "NL Hold'em (MTT & Cash 2–6max)")}</span>
              </div>

              <h2 style={{ margin: 0, fontSize: 19, lineHeight: 1.25 }}>
                {tr(
                  'Найдите самые дорогие ошибки в своей базе за минуты',
                  'Find the biggest leaks in your database in minutes'
                )}
              </h2>

              <p className="dim" style={{ margin: 0, fontSize: 13, lineHeight: 1.5 }}>
                {tr(
                  'Анализ NLH-раздач (MTT и без-анте кеш 2–6max) по 16 темам: вероятности моделей, реплеер и разбор с Булочкой.',
                  'NLH leak analysis (MTT & no-ante Cash 2–6max) across 16 spots: model probabilities, replayer, and Bulochka review.'
                )}
              </p>

              <div className="bul-reward-box">
                <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 650, color: 'var(--accent)' }}>
                  <Gift size={14} />
                  {tr('Бесплатный старт для пользователей Bulochka-h5', 'Free starter pack for Bulochka-h5 users')}
                </div>
                <div className="dim">
                  {tr(
                    '1. Войдите по коду на почту (единый аккаунт с bulochka.gg) — сразу получите 10 000 раздач на 30 дней (Вычитка ×1, точечный разбор ×20).\n2. Потратьте 5 000 раздач — автоматически начислятся +5 кредитов Булочки на любые модели.',
                    '1. Sign in via email code (unified bulochka.gg account) — get 10,000 hands for 30 days (Vychitka ×1, single-hand eval ×20).\n2. Spend 5,000 hands — unlock +5 Bulochka credits for any model automatically.'
                  )
                    .split('\n')
                    .map((line, idx) => (
                      <div key={idx}>{line}</div>
                    ))}
                </div>
              </div>

              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <button
                  type="button"
                  className="pd-btn gold"
                  disabled={startingBrowser}
                  onClick={() => void handleBrowserConnect()}
                >
                  <ExternalLink size={14} />
                  {startingBrowser
                    ? tr('Открываем bulochka.gg…', 'Opening bulochka.gg…')
                    : tr('Войти в Bulochka.gg (по почте)', 'Sign in to Bulochka.gg (Email)')}
                </button>
              </div>

              <div style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
                <input
                  type="password"
                  className="pd-input mono"
                  style={{ flex: '1 1 0', height: 32, fontSize: 12 }}
                  value={inlineKey}
                  onChange={(e) => setInlineKey(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') void handleConnectInline();
                  }}
                  placeholder={tr('Или вставьте API-ключ vyk_…', 'Or paste vyk_… API key')}
                />
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={connecting || !inlineKey.trim()}
                  onClick={() => void handleConnectInline()}
                >
                  <KeyRound size={12} />
                  {connecting ? tr('Проверка…', 'Checking…') : tr('Подключить', 'Connect')}
                </button>
              </div>
            </div>

            <div className="bul-card" style={{ alignSelf: 'center' }}>
              <div className="bul-card-head">
                <span className="bul-card-title">
                  <Sparkles size={12} style={{ color: 'var(--accent)' }} />
                  {tr('Пример ответа моделей (Тёрн · 3BP)', 'Sample Model Output (Turn · 3BP)')}
                </span>
                <span className="bul-zone-pill zone-red">&lt;10%</span>
              </div>
              <ModelBarsBlock
                decision={DEMO_MISTAKE_DECISION}
                sizeLo={DEMO_SIZE_LO}
                sizeHi={DEMO_SIZE_HI}
                lang={lang}
              />
              <div className="bul-ask-item">
                <div className="bul-ask-q">
                  <b>{tr('Булочка (Неоновая)', 'Bulochka (Neon)')}</b> · {tr('пример разбора', 'sample note')}
                </div>
                <BulochkaMarkdown
                  text={tr(
                    'Все три модели (**94–96%**) продолжают ставить тёрн **66% банка**. Чек отдаёт оппоненту бесплатную реализацию эквити с руками вроде `Ah Jd` и `Kc Qc`.',
                    'All three models (**94–96%**) barrel turn for **66% pot**. Checking gives villain free equity realization with hands like `Ah Jd` and `Kc Qc`.'
                  )}
                />
              </div>
            </div>
          </div>
        </div>
      </div>
  );

  if (!connected && allMistakes.length === 0 && !hasLocalStudy && workspaceMode !== 'study') {
    return disconnectedShowcase;
  }

  const inProgressHands = preview?.in_progress_hands || activeHandsTotal;
  const completedSentHands = Math.max(0, (preview?.already_sent ?? 0) - inProgressHands);

  return (
    <div className="vy-shell">
      {/* Top Action & Mode Switcher Bar */}
      <div className="vy-topbar">
        <div style={{ display: 'grid', gap: 4, minWidth: 0 }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            <span className="bul-brand-pill">
              <Sparkles size={11} />
              Bulochka.gg · {tr('Вычитка', 'Vychitka')}
            </span>

            <div className="pd-seg sm bul-mode-tabs" role="tablist" aria-label={tr('Режим Вычитки', 'Vychitka mode')}>
              <button
                type="button"
                role="tab"
                aria-selected={workspaceMode === 'mistakes'}
                aria-pressed={workspaceMode === 'mistakes'}
                onClick={() => setWorkspaceMode('mistakes')}
              >
                <Target size={11} style={{ marginRight: 4 }} />
                {tr('Ошибки (<20%)', 'Mistakes (<20%)')}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={workspaceMode === 'study'}
                aria-pressed={workspaceMode === 'study'}
                onClick={() => setWorkspaceMode('study')}
              >
                <BookOpen size={11} style={{ marginRight: 4 }} />
                {tr('Обучение · Споты', 'Study · Spots')}
              </button>
            </div>

            {(() => {
              const hdrText = hasPendingSpot
                ? `${tr('Спот из попапа:', 'Popup spot:')} ${pendingSpotLabel || `${pendingHandUids?.length ?? 0} ${tr('рук', 'hands')}`}`
                : mistakeScope === 'cabinet'
                  ? cabinetState?.label
                    ? `${tr('Кабинет', 'Cabinet')}: ${cabinetState.label}`
                    : tr('Кабинет bulochka.gg', 'Bulochka.gg Cabinet')
                  : subjectLabel;
              return (
                <b
                  title={hdrText}
                  style={{
                    fontSize: 13,
                    maxWidth: 300,
                    overflow: 'hidden',
                    textOverflow: 'ellipsis',
                    whiteSpace: 'nowrap',
                    display: 'inline-block',
                  }}
                >
                  {hdrText}
                </b>
              );
            })()}
            {!hasPendingSpot && subject.kind === 'alias' ? (
              <span className="pd-badge gold" style={{ fontSize: 10.5 }}>
                {tr('Алиас', 'Alias')}
                {preview?.hero_player_ids && preview.hero_player_ids.length > 0
                  ? ` · ${preview.hero_player_ids.length} ${tr('ник.', 'nicks')}`
                  : ''}
              </span>
            ) : null}
            {hasPendingSpot ? (
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => onClearPendingHands?.()}
                title={tr('Вернуться к выборке игрока', 'Return to active player sample')}
              >
                <X size={11} />
                {tr('Сбросить спот', 'Clear spot')}
              </button>
            ) : null}
          </div>

          <div className="faint" style={{ fontSize: 11.5 }}>
            {syncingCabinet ? (
              <span style={{ color: 'var(--accent)' }}>
                {tr('Синхронизируем кабинет bulochka.gg (школьные и прошлые разборы)…', 'Syncing bulochka.gg cabinet (school & prior analyses)…')}
              </span>
            ) : previewLoading ? (
              tr('Считаем новые NLH-раздачи в базе…', 'Scanning eligible NLH hands…')
            ) : preview?.warning ? (
              <span style={{ color: 'var(--warn)' }}>{preview.warning}</span>
            ) : preview ? (
              <>
                {tr('Новых NLH:', 'New NLH:')}{' '}
                <b style={{ color: 'var(--text)' }}>{fmtInt(preview.new_to_send)}</b>
                {preview.known_cards_pct != null && preview.known_cards_pct < 50 ? (
                  <span
                    style={{ color: 'var(--warn)' }}
                    title={tr(
                      'Майнинг-выборка с закрытыми картами на префлопе: доступны только шоудауны.',
                      'Mining sample with mostly hidden cards: only showdown hands can be evaluated.'
                    )}
                  >
                    {' '}· {tr(`карты известны: ${preview.known_cards_pct.toFixed(1)}% (майнинг)`, `known cards: ${preview.known_cards_pct.toFixed(1)}% (mining)`)}
                  </span>
                ) : null}
                {preview.is_cabinet_owner !== false && (preview.already_in_cabinet ?? 0) > 0 ? (
                  <span
                    style={{ color: 'var(--hero)' }}
                    title={tr(
                      'Эти дни уже разобраны в вашем кабинете bulochka.gg (автовыгрузка школы или прошлые загрузки) и не будут отправлены повторно.',
                      'These days are already analyzed in your bulochka.gg cabinet and will not be re-uploaded or double-charged.'
                    )}
                  >
                    {' '}· {preview.cabinet_school_auto_upload ? tr('в кабинете школы', 'in school cabinet') : tr('в кабинете', 'in cabinet')}:{' '}
                    {fmtInt(preview.already_in_cabinet ?? 0)}
                    {preview.cabinet_covered_until ? ` (${tr('по', 'thru')} ${preview.cabinet_covered_until})` : ''}
                  </span>
                ) : preview.is_cabinet_owner !== false && cabinetState && cabinetState.total_hands > 0 ? (
                  <span>
                    {' '}· {tr('кабинет', 'cabinet')}: {fmtInt(cabinetState.total_hands)} {tr('рук', 'hands')}
                    {cabinetState.last_day ? ` (${tr('по', 'thru')} ${cabinetState.last_day})` : ''}
                  </span>
                ) : null}
                {inProgressHands > 0 ? (
                  <>
                    {' '}· <span style={{ color: 'var(--accent)' }}>{tr('в проверке', 'in progress')}: {fmtInt(inProgressHands)}</span>
                  </>
                ) : null}
                {completedSentHands > 0 ? (
                  <> · {tr('из H2N5', 'via H2N5')}: {fmtInt(completedSentHands)}</>
                ) : null}
                {(preview.skipped_no_decision ?? 0) > 0 ? (
                  <span
                    title={tr(
                      'Волки на BB и авто-олл-ины на блайндах/анте без решений героя не требуют проверки и не тратят лимит.',
                      'BB walks and forced blind/ante all-ins have no hero decisions and do not consume quota.'
                    )}
                  >
                    {' '}· {tr('без решений', 'no decisions')}: {fmtInt(preview.skipped_no_decision ?? 0)}
                  </span>
                ) : null}
                {preview.skipped_non_mtt_or_plo > 0 ? (
                  <span
                    title={tr(
                      'Раздачи вне формата Вычитки: кеш с анте, 7–9max, страддлы, PLO',
                      'Hands outside supported formats: Cash w/ ante, 7–9max, straddles, PLO'
                    )}
                  >
                    {' '}· {tr('неподх.', 'unsupported')}: {fmtInt(preview.skipped_non_mtt_or_plo)}
                  </span>
                ) : null}
              </>
            ) : cabinetState && cabinetState.total_hands > 0 ? (
              <span>
                {tr('В кабинете:', 'In cabinet:')}{' '}
                <b style={{ color: 'var(--text)' }}>{fmtInt(cabinetState.total_hands)}</b> {tr('рук', 'hands')}
                {cabinetState.last_day ? ` (${tr('по', 'thru')} ${cabinetState.last_day})` : ''}
                {cabinetState.synced_mistakes_total > 0
                  ? ` · ${tr('ошибок в кэше:', 'cached mistakes:')} ${fmtInt(cabinetState.synced_mistakes_total)}`
                  : ''}
              </span>
            ) : null}
          </div>
        </div>

        <div className="vy-stat-pills">
          {acc ? (
            <>
              <span
                className={`vy-balance-pill ${acc.hands_left != null && acc.hands_left <= 0 ? 'warn' : ''}`}
              >
                <span>{tr('Вычитка:', 'Hands:')}</span>
                <b>{acc.hands_left != null ? fmtInt(acc.hands_left) : '--'}</b>
              </span>
              {acc.eval_left != null ? (
                <span className="vy-balance-pill">
                  <span>{tr('Разборы:', 'Evals:')}</span>
                  <b>{fmtInt(acc.eval_left)}</b>
                </span>
              ) : null}
              <span className="vy-balance-pill">
                <span>{tr('Булочка:', 'Credits:')}</span>
                <b>{acc.credits_balance != null ? fmtInt(acc.credits_balance) : '--'}</b>
              </span>
              {trial?.active ||
              (acc.hands_left != null && acc.hands_left < 3000) ||
              (acc.credits_balance != null && acc.credits_balance === 0) ? (
                <button
                  type="button"
                  className="pd-btn xs gold"
                  onClick={() => openBulochkaTopup(recommendVychitkaTopupTab(acc))}
                  title={tr('Оформить подписку или докупить раздачи на bulochka.gg', 'Upgrade plan or buy hand packs on bulochka.gg')}
                >
                  <ExternalLink size={11} />
                  {tr('Докупить', 'Top up')}
                </button>
              ) : null}
            </>
          ) : null}

          {/* Compact Upload History Popover (portal-clamped inside viewport!) */}
          {uploads.length > 0 ? (
            <>
              <button
                ref={historyBtnRef}
                type="button"
                className={`pd-btn sm ${historyOpen ? 'active' : 'ghost'}`}
                onClick={() => setHistoryOpen((v) => !v)}
                aria-expanded={historyOpen}
                title={tr('История отправленных пачек', 'Upload history')}
              >
                {hasActiveUploads ? <span className="pop-eval-dot" /> : <History size={13} />}
                <span>
                  {tr('История', 'History')} ({uploads.length})
                </span>
              </button>

              <AnchoredPopover
                open={historyOpen}
                anchorRef={historyBtnRef}
                onClose={() => setHistoryOpen(false)}
                align="right"
                className="vy-history-popover"
                ariaLabel={tr('История загрузок', 'Upload History')}
              >
                <div className="vy-popover-head">
                  <b>{tr('История загрузок', 'Upload History')}</b>
                </div>
                <div className="vy-history-list">
                  {orderedHistoryUploads.map((u) => {
                    const failed = u.status === 'error';
                    const active = isActiveUploadStatus(u.status);
                    const statusLabel = failed
                      ? tr('Ошибка', 'Error')
                      : u.status === 'processing'
                        ? tr('Обработка…', 'Processing…')
                        : u.status === 'uploading'
                          ? tr('Загрузка…', 'Uploading…')
                          : u.status === 'queued'
                            ? tr('В очереди…', 'Queued…')
                            : tr('В работе…', 'Running…');
                    return (
                      <div key={u.remote_upload_id} className="vy-history-row">
                        <div style={{ minWidth: 0, display: 'grid', gap: 2 }}>
                          <div style={{ fontSize: 12, fontWeight: 600, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }} title={u.name || u.subject_label}>
                            {u.name || u.subject_label}
                          </div>
                          <div className="faint" style={{ fontSize: 11 }}>
                            {fmtDateCompact(u.created_at)} · {fmtInt(u.hands_sent)} {tr('рук', 'hands')}
                            {u.status === 'done'
                              ? ` · ${fmtInt(u.mistakes_count)} ${tr('груб. ош.', 'err')}`
                              : failed && u.error_text
                                ? ` · ${u.error_text}`
                                : ''}
                          </div>
                        </div>
                        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flex: 'none' }}>
                          {u.status === 'done' ? (
                            <span
                              style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 11, color: 'var(--hero)', fontWeight: 600 }}
                            >
                              <CheckCircle2 size={12} />
                              {tr('Готово', 'Done')}
                            </span>
                          ) : (
                            <>
                              <span style={{ fontSize: 11, color: failed ? 'var(--a-allin)' : active ? 'var(--accent)' : 'var(--dim)', fontWeight: 600 }}>
                                {statusLabel}
                              </span>
                              <button
                                type="button"
                                className="pd-btn xs ghost icon-only"
                                style={{ height: 22, width: 22 }}
                                disabled={syncingId === u.remote_upload_id}
                                onClick={() => void handleSyncOne(u.remote_upload_id)}
                                title={tr('Проверить статус на сервере сейчас', 'Check server status now')}
                              >
                                <RefreshCw size={11} />
                              </button>
                            </>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              </AnchoredPopover>
            </>
          ) : null}

          {!connected ? (
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={startingBrowser}
              onClick={() => void handleBrowserConnect()}
            >
              <ExternalLink size={13} />
              {startingBrowser
                ? tr('Открываем bulochka.gg…', 'Opening bulochka.gg…')
                : tr('Войти в Bulochka.gg', 'Sign in to Bulochka.gg')}
            </button>
          ) : (
            <>
              <button
                type="button"
                className="pd-btn sm"
                disabled={syncingCabinet}
                onClick={() => void handleSyncCabinet({ force: false, silent: false })}
                title={tr(
                  'Скачать все уже вычитанные ошибки из кабинета bulochka.gg (включая школьную автовыгрузку) и защитить эти дни от повторной отправки',
                  'Pull all analyzed mistakes from your bulochka.gg cabinet (including school auto-uploads) and protect those days from re-uploading'
                )}
              >
                <RefreshCw size={13} className={syncingCabinet ? 'spin' : undefined} />
                {syncingCabinet ? tr('Синхр…', 'Syncing…') : tr('Синхр. кабинет', 'Sync Cabinet')}
              </button>

              {preview?.cabinet_sync_required ? (
                <button
                  type="button"
                  className="pd-btn sm gold"
                  disabled={syncingCabinet}
                  onClick={() => void handleSyncCabinet({ force: true, silent: false })}
                >
                  <RefreshCw size={13} />
                  {syncingCabinet ? tr('Синхронизация…', 'Syncing…') : tr('Синхронизировать кабинет Bulochka', 'Sync Bulochka Cabinet')}
                </button>
              ) : (
                <button
                  type="button"
                  className={
                    !previewLoading && preview && preview.will_send > 0 ? 'pd-btn sm gold' : 'pd-btn sm'
                  }
                  disabled={
                    previewLoading ||
                    uploading ||
                    syncingCabinet ||
                    hasActiveUploads ||
                    !preview ||
                    (preview.will_send === 0 && preview.eligible_mtt_nlh === 0)
                  }
                  onClick={openConfirmModal}
                  title={
                    !previewLoading && preview && preview.will_send === 0 && preview.eligible_mtt_nlh > 0
                      ? tr(
                          'Открыть выбор раздач (в том числе ранее отправлявшихся)',
                          'Open hand selection (including previously uploaded hands)'
                        )
                      : undefined
                  }
                >
                  <Send size={13} />
                  {previewLoading
                    ? tr('Считаем…', 'Scanning…')
                    : uploading
                      ? tr('Отправка…', 'Uploading…')
                      : preview && preview.will_send > 0
                        ? tr(`Проверить ${fmtInt(preview.will_send)} раздач`, `Analyze ${fmtInt(preview.will_send)} hands`)
                        : hasActiveUploads
                          ? tr('Идёт проверка…', 'Processing…')
                          : preview && preview.eligible_mtt_nlh > 0
                            ? tr('Повторить / Выбрать', 'Re-upload / Select')
                            : tr('Нет подходящих раздач', 'No eligible hands')}
                </button>
              )}
            </>
          )}

          <button
            type="button"
            className="pd-btn sm ghost"
            onClick={onOpenSettings}
            title={tr('Настройки ключа Bulochka.gg', 'Bulochka.gg key settings')}
          >
            <KeyRound size={13} />
          </button>
        </div>
      </div>

      {/* Trial Reward Progress Strip (only when locked_need_hands) */}
      {trial?.active && trial.neon_reward_status === 'locked_need_hands' ? (
        <div className="bul-reward-box" style={{ padding: '7px 11px' }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
            <span style={{ fontWeight: 650, color: 'var(--accent)', display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <Gift size={13} />
              {tr(
                `Награда триала: потратьте ${fmtInt(trial.neon_reward_hands_need ?? 5000)} раздач и получите +${trial.neon_reward_credits ?? 5} кредитов Булочки на любые модели`,
                `Trial reward: spend ${fmtInt(trial.neon_reward_hands_need ?? 5000)} hands to unlock +${trial.neon_reward_credits ?? 5} Bulochka credits for any model`
              )}
            </span>
            <span className="mono dim">
              {fmtInt(trial.neon_reward_hands_done ?? 0)} / {fmtInt(trial.neon_reward_hands_need ?? 5000)}
            </span>
          </div>
          <div className="bul-progress-track">
            <div
              className="bul-progress-fill"
              style={{
                width: `${Math.min(
                  100,
                  Math.round(
                    ((trial.neon_reward_hands_done ?? 0) / Math.max(1, trial.neon_reward_hands_need ?? 5000)) * 100
                  )
                )}%`,
              }}
            />
          </div>
        </div>
      ) : null}

      {/* Workspace Body: Spot Study (`study_all` + single evals) vs Mistakes (`<20%`) */}
      {workspaceMode === 'study' ? (
        <BulochkaStudySpotsPane
          dbKey={dbKey}
          dbIdentity={stableDb}
          subject={subject}
          bulochkaStatus={bulochkaStatus}
          pendingStudySetId={pendingStudySetId}
          onConsumedPendingStudySet={onConsumedPendingStudySet}
          refreshRev={studySpotsRefreshRev}
          onBulochkaChanged={onBulochkaChanged}
          onNotify={onNotify}
        />
      ) : !connected && allMistakes.length === 0 ? disconnectedShowcase : (
        <>
          {/* Aggregated Active Upload Banner (ONLY shown while batches are active — zero clutter when done!) */}
          {hasActiveUploads ? (
        <div className="vy-active-banner" role="status">
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
            <span className="pop-eval-dot" />
            <span>
              <b style={{ color: 'var(--text)' }}>
                {tr(
                  `Идёт Вычитка: ${fmtInt(activeHandsTotal)} раздач`,
                  `Vychitka running: ${fmtInt(activeHandsTotal)} hands`
                )}
              </b>
              {activeUploads.length > 1 ? (
                <>
                  {' · '}
                  <span className="dim">
                    {tr(`${activeUploads.length} пач.`, `${activeUploads.length} batches`)}
                  </span>
                </>
              ) : null}
            </span>
          </div>
          <button
            type="button"
            className="pd-btn xs ghost"
            disabled={syncingId != null}
            onClick={() => void handleRefreshActiveUploads()}
          >
            <RefreshCw size={11} />
            {syncingId != null ? tr('Проверка…', 'Checking…') : tr('Обновить', 'Refresh')}
          </button>
        </div>
      ) : null}

      {/* SINGLE Ultra-Compact Aggregated Filter & Sort Bar (0 ms in-RAM filtering, saves ~95 px!) */}
      <div className="vy-unified-bar">
        <div className="vy-unified-left">
          {/* 0. Source scope toggle: Global Cabinet vs Current DB Player */}
          <div className="pd-seg" role="group" aria-label={tr('Источник ошибок', 'Mistakes source')}>
            <button
              type="button"
              aria-pressed={mistakeScope === 'cabinet'}
              onClick={() => setMistakeScope('cabinet')}
              title={tr(
                'Все ошибки вашего кабинета bulochka.gg независимо от открытой базы и игрока сверху',
                'All mistakes synced from your bulochka.gg cabinet regardless of open DB or top-bar player'
              )}
            >
              {tr('Кабинет', 'Cabinet')}
            </button>
            <button
              type="button"
              aria-pressed={mistakeScope === 'db'}
              disabled={!dbKey}
              onClick={() => setMistakeScope('db')}
              title={
                dbKey
                  ? tr('Ошибки только по текущему игроку и активной базе .pddb', 'Mistakes scoped to current player in active .pddb')
                  : tr('Откройте базу .pddb для фильтра по текущему игроку', 'Open a .pddb database for current-player view')
              }
            >
              {tr('Текущий игрок', 'Current player')}
            </button>
          </div>

          {/* 1. Zone segmented toggle */}
          <div className="pd-seg" role="group" aria-label={tr('Зона ошибки', 'Mistake zone')}>
            {(
              [
                { id: 'all', label: `${tr('Все', 'All')} (${fmtInt(zoneCounts.all)})` },
                { id: '<10%', label: `<10% (${fmtInt(zoneCounts.severe)})` },
                { id: '10-20%', label: `10–20% (${fmtInt(zoneCounts.warn)})` },
              ] as const
            ).map((z) => (
              <button
                key={z.id}
                type="button"
                aria-pressed={zoneFilter === z.id}
                onClick={() => setZoneFilter(z.id)}
              >
                {z.label}
              </button>
            ))}
          </div>

          {/* 2. Street compact select with live counts */}
          <PdSelect
            size="sm"
            ariaLabel={tr('Фильтр по улице', 'Street filter')}
            value={streetFilter}
            style={{ minWidth: 122 }}
            options={[
              { value: '', label: `${tr('Все улицы', 'All streets')} (${fmtInt(streetCounts.total)})` },
              { value: 'preflop', label: `${tr('Префлоп', 'Preflop')} (${fmtInt(streetCounts.preflop)})` },
              { value: 'flop', label: `${tr('Флоп', 'Flop')} (${fmtInt(streetCounts.flop)})` },
              { value: 'turn', label: `${tr('Тёрн', 'Turn')} (${fmtInt(streetCounts.turn)})` },
              { value: 'river', label: `${tr('Ривер', 'River')} (${fmtInt(streetCounts.river)})` },
            ]}
            onChange={(val) => setStreetFilter(val)}
          />

          {/* 2b. Conditional format filter (hidden on pure-MTT views!) */}
          {formatCounts.hasCashOrSpin ? (
            <PdSelect
              size="sm"
              ariaLabel={tr('Фильтр по формату', 'Format filter')}
              value={formatFilter}
              testId="vy-format-filter"
              style={{ minWidth: 138 }}
              options={[
                { value: 'all', label: `${tr('Все форматы', 'All formats')} (${fmtInt(formatCounts.total)})` },
                ...(formatCounts.mtt > 0
                  ? [{ value: 'mtt', label: `MTT (${fmtInt(formatCounts.mtt)})` }]
                  : []),
                ...(formatCounts.cash > 0
                  ? [{ value: 'cash', label: `${tr('Кэш 3–6max', 'Cash 3–6max')} (${fmtInt(formatCounts.cash)})` }]
                  : []),
                ...(formatCounts.cash_hu > 0
                  ? [{ value: 'cash_hu', label: `${tr('Кэш HU', 'Cash HU')} (${fmtInt(formatCounts.cash_hu)})` }]
                  : []),
                ...(formatCounts.spin > 0
                  ? [{ value: 'spin', label: `${tr('Спины', 'Spin')} (${fmtInt(formatCounts.spin)})` }]
                  : []),
              ]}
              onChange={(val) => setFormatFilter(val as VychitkaFormatFilter)}
            />
          ) : null}

          {/* 2c. Hero nickname filter when cabinet contains multiple nicks */}
          {mistakeScope === 'cabinet' && nickOptions.length >= 2 ? (
            <PdSelect
              size="sm"
              ariaLabel={tr('Фильтр по нику', 'Nickname filter')}
              value={nickFilter}
              style={{ minWidth: 126 }}
              options={[
                { value: '', label: `${tr('Все ники', 'All nicks')} (${fmtInt(formatFilteredTotal)})` },
                ...nickOptions.map((n) => ({
                  value: n.nick,
                  label: `${n.nick} (${fmtInt(n.count)})`,
                })),
              ]}
              onChange={(val) => setNickFilter(val)}
            />
          ) : null}

          {/* 3. Grouped 2-Column Topics Popover (all 16 topics cleanly aggregated into ONE button!) */}
          <div className="pd-popover-anchor">
            <button
              ref={topicBtnRef}
              type="button"
              className={`pd-btn sm ${topicFilter ? 'active' : 'ghost'}`}
              aria-expanded={topicMenuOpen}
              onClick={() => setTopicMenuOpen((v) => !v)}
            >
              <Filter size={12} />
              <span>
                {topicFilter
                  ? `${tr('Тема:', 'Topic:')} ${topicFilter}`
                  : tr(`Темы (${topicStats.allTopics.length})`, `Topics (${topicStats.allTopics.length})`)}
              </span>
              {topicFilter ? (
                <span
                  role="button"
                  tabIndex={0}
                  aria-label={tr('Сбросить тему', 'Clear topic')}
                  onClick={(e) => {
                    e.stopPropagation();
                    setTopicFilter('');
                  }}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.stopPropagation();
                      setTopicFilter('');
                    }
                  }}
                  style={{ display: 'inline-flex', alignItems: 'center', marginLeft: 2 }}
                >
                  <X size={11} />
                </span>
              ) : (
                <ChevronDown size={12} />
              )}
            </button>

            <AnchoredPopover
              open={topicMenuOpen}
              anchorRef={topicBtnRef}
              onClose={() => setTopicMenuOpen(false)}
              align="left"
              className="vy-topics-popover"
              ariaLabel={tr('Покерные темы (16 спотов)', 'Poker Topics (16 spots)')}
            >
                <div className="vy-popover-head">
                  <b>{tr('Покерные темы (16 спотов)', 'Poker Topics (16 spots)')}</b>
                  <button
                    type="button"
                    className={`pd-btn xs ${topicFilter === '' ? 'active' : 'ghost'}`}
                    onClick={() => {
                      setTopicFilter('');
                      setTopicMenuOpen(false);
                    }}
                  >
                    {tr('Все темы', 'All topics')} ({fmtInt(topicStats.total)})
                  </button>
                </div>

                {topicStats.allTopics.length === 0 ? (
                  <div className="faint" style={{ fontSize: 12, padding: '8px 4px' }}>
                    {tr('Нет тем под текущие фильтры', 'No topics under current filters')}
                  </div>
                ) : (
                  <div className="vy-topics-cols">
                    <div className="vy-topics-group">
                      <div className="vy-topics-group-title">{tr('Префлоп · Открытия и защита', 'Preflop · Opens & Defense')}</div>
                      <div className="vy-topics-grid">
                        {topicStats.preflop.length > 0 ? (
                          topicStats.preflop.map((t) => (
                            <button
                              key={t.topic}
                              type="button"
                              className={`vy-topic-option ${topicFilter === t.topic ? 'active' : ''}`}
                              onClick={() => {
                                setTopicFilter(topicFilter === t.topic ? '' : t.topic);
                                setTopicMenuOpen(false);
                              }}
                            >
                              <span>{t.topic}</span>
                              <span className="num faint">{fmtInt(t.count)}</span>
                            </button>
                          ))
                        ) : (
                          <span className="faint" style={{ fontSize: 11.5 }}>—</span>
                        )}
                      </div>
                    </div>

                    <div className="vy-topics-group">
                      <div className="vy-topics-group-title">{tr('Постфлоп · Типы банков', 'Postflop · Pot Types')}</div>
                      <div className="vy-topics-grid">
                        {topicStats.postflop.length > 0 ? (
                          topicStats.postflop.map((t) => (
                            <button
                              key={t.topic}
                              type="button"
                              className={`vy-topic-option ${topicFilter === t.topic ? 'active' : ''}`}
                              onClick={() => {
                                setTopicFilter(topicFilter === t.topic ? '' : t.topic);
                                setTopicMenuOpen(false);
                              }}
                            >
                              <span>{t.topic}</span>
                              <span className="num faint">{fmtInt(t.count)}</span>
                            </button>
                          ))
                        ) : (
                          <span className="faint" style={{ fontSize: 11.5 }}>—</span>
                        )}
                      </div>
                    </div>
                  </div>
                )}
            </AnchoredPopover>
          </div>

          {/* 4. Compact status toggles */}
          <button
            type="button"
            className={`pd-btn sm ${onlyUnreviewed ? 'active' : 'ghost'}`}
            aria-pressed={onlyUnreviewed}
            onClick={() => setOnlyUnreviewed((v) => !v)}
          >
            <Check size={12} />
            {tr(`Неразобр. (${fmtInt(statusCounts.unreviewed)})`, `Unreviewed (${fmtInt(statusCounts.unreviewed)})`)}
          </button>

          <button
            type="button"
            className={`pd-btn sm ${onlyStarred ? 'active' : 'ghost'}`}
            aria-pressed={onlyStarred}
            onClick={() => setOnlyStarred((v) => !v)}
          >
            <Star size={12} fill={onlyStarred ? 'currentColor' : 'none'} />
            {statusCounts.starred > 0
              ? `${tr('Избр.', 'Starred')} (${fmtInt(statusCounts.starred)})`
              : tr('Избр.', 'Starred')}
          </button>

          <div style={{ position: 'relative', width: 175, display: 'inline-flex', alignItems: 'center' }}>
            <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
            <input
              className="pd-input xs"
              data-testid="vy-mistake-search"
              style={{ width: '100%', paddingLeft: 24, height: 27 }}
              value={mistakeSearch}
              onChange={(e) => setMistakeSearch(e.target.value)}
              placeholder={tr('Поиск (#ID, карты, ник…)', 'Search (#ID, cards, nick…)')}
            />
          </div>

          {hasAnyActiveFilter ? (
            <button
              type="button"
              className="pd-btn xs ghost"
              style={{ color: 'var(--dim)' }}
              onClick={resetAllMistakeFilters}
              title={tr('Сбросить все фильтры', 'Reset all filters')}
            >
              <X size={11} />
              {tr('Сбросить', 'Reset')}
            </button>
          ) : null}
        </div>

        {/* 5. Sort selector (default: Date newest first!) + Found count */}
        <div className="vy-unified-right">
          <span className="faint" style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 11.5 }}>
            <ArrowDownUp size={12} />
          </span>
          <PdSelect
            size="sm"
            ariaLabel={tr('Сортировка списка ошибок', 'Sort mistakes list')}
            value={sortMode}
            style={{ minWidth: 168 }}
            options={[
              { value: 'date_desc', label: tr('По дате (новые)', 'Date (newest)') },
              { value: 'date_asc', label: tr('По дате (старые)', 'Date (oldest)') },
              { value: 'severity', label: tr('По тяжести (<10%)', 'Severity (<10%)') },
              { value: 'pot_desc', label: tr('Крупные банки Hero (|bb|)', 'Hero big pots (|bb|)') },
            ]}
            onChange={(val) => setSortMode(val as VychitkaSortMode)}
          />
          <span className="faint num" style={{ fontSize: 12, whiteSpace: 'nowrap' }}>
            {tr('Найдено:', 'Found:')} <b style={{ color: 'var(--text)' }}>{fmtInt(filteredMistakes.length)}</b>
          </span>
          {onOpenExport ? (
            <button
              type="button"
              className="pd-btn sm"
              data-testid="vychitka-export-btn"
              disabled={filteredMistakes.length === 0}
              onClick={() =>
                onOpenExport({
                  mode: 'vychitka',
                  scope: mistakeScope,
                  zone: zoneFilter,
                  street: streetFilter,
                  topic: topicFilter,
                  heroNick: mistakeScope === 'cabinet' ? nickFilter : '',
                  onlyUnreviewed,
                  onlyStarred,
                })
              }
              title={tr(
                'Экспортировать раздачи с текущими фильтрами Вычитки (.txt / .zip)',
                'Export mistakes matching active Vychitka filters (.txt / .zip)'
              )}
            >
              <Download size={12} />
              {tr('Экспорт', 'Export')}
            </button>
          ) : null}
        </div>
      </div>

      {/* Main Split Workspace: Mistakes List + Live Table Replayer + BulochkaHandPanel */}
      {filteredMistakes.length === 0 ? (
        <div className="pd-panel vy-empty-panel">
          {hasActiveUploads && allMistakes.length === 0 ? (
            <div style={{ textAlign: 'center', maxWidth: 500, display: 'grid', gap: 10 }}>
              <div style={{ display: 'inline-flex', alignItems: 'center', justifyContent: 'center', gap: 8 }}>
                <span className="pop-eval-dot" />
                <b style={{ fontSize: 15 }}>
                  {tr(
                    `Вычитка в процессе — проверяем ${fmtInt(activeHandsTotal)} раздач`,
                    `Vychitka in progress — scanning ${fmtInt(activeHandsTotal)} hands`
                  )}
                </b>
              </div>
              <span className="dim" style={{ fontSize: 12.5, lineHeight: 1.55 }}>
                {tr(
                  `В работе ${activeUploads.length} ${activeUploads.length === 1 ? 'пачка' : 'пач.'}. Как только сервер bulochka.gg закончит прогон, все ошибки автоматически скачаются и навсегда сохранятся в этой базе — можете спокойно переключаться на Попапы или Ресерчи.`,
                  `${activeUploads.length} batch(es) currently running on bulochka.gg. Mistakes will download and save permanently into this database automatically — feel free to use Popups or Research while waiting.`
                )}
              </span>
              <div style={{ display: 'flex', justifyContent: 'center', gap: 8, marginTop: 4 }}>
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={syncingId != null}
                  onClick={() => void handleRefreshActiveUploads()}
                >
                  <RefreshCw size={12} />
                  {syncingId != null ? tr('Проверка статуса…', 'Checking status…') : tr('Обновить статус сейчас', 'Refresh status now')}
                </button>
              </div>
            </div>
          ) : (() => {
            const alreadyCheckedAny =
              (preview?.already_sent ?? 0) > 0 ||
              (preview?.is_cabinet_owner !== false && (preview?.already_in_cabinet ?? 0) > 0) ||
              uploads.some((u) => u.status === 'done');
            return (
              <div style={{ textAlign: 'center', maxWidth: 480, display: 'grid', gap: 8 }}>
                <b style={{ fontSize: 14.5 }}>
                  {loadingMistakes || syncingCabinet
                    ? tr('Загружаем ошибки Вычитки…', 'Loading Vychitka mistakes…')
                    : hasAnyActiveFilter
                      ? tr('Нет ошибок под выбранные фильтры', 'No mistakes match active filters')
                      : mistakeScope === 'cabinet'
                        ? tr('Ошибок Вычитки в кабинете пока нет', 'No cabinet Vychitka mistakes synced yet')
                        : alreadyCheckedAny
                          ? tr('В проверенных раздачах ошибок (<20%) не найдено', 'No mistakes (<20%) found in checked hands')
                          : tr('Ошибок Вычитки для этого игрока пока нет', 'No Vychitka mistakes for this player yet')}
                </b>
                <span className="dim" style={{ fontSize: 12.5, lineHeight: 1.5 }}>
                  {hasAnyActiveFilter
                    ? tr(
                        'Снимите часть фильтров сверху, чтобы увидеть остальные найденные раздачи.',
                        'Clear one or more filters above to see the remaining cached mistakes.'
                      )
                    : mistakeScope === 'cabinet'
                      ? tr(
                          'Нажмите «Синхр. кабинет» сверху, чтобы загрузить ваши уже разобранные ошибки из bulochka.gg (работает с любой базой .pddb или без неё).',
                          'Click "Sync Cabinet" above to pull analyzed hands from your bulochka.gg cabinet (works with any .pddb or none).'
                        )
                      : alreadyCheckedAny
                        ? tr(
                            'Здесь отображаются только отклонения от моделей ниже 20%. Верные OK-руки и разовые /evaluate-разборы доступны во вкладке «Обучение · Споты».',
                            'Only decisions below 20% model probability appear here. Valid OK hands and single /evaluate reviews live in "Study · Spots".'
                          )
                        : tr(
                            'Нажмите «Проверить раздачи» сверху, чтобы отправить новые NLH-руки (MTT или без-анте кеш 2–6max) текущего игрока на bulochka.gg.',
                            'Click "Analyze hands" above to scan new NLH hands (MTT or no-ante Cash 2–6max) for the active player on bulochka.gg.'
                          )}
                </span>
                <div style={{ display: 'flex', justifyContent: 'center', gap: 8, marginTop: 4, flexWrap: 'wrap' }}>
                  {hasAnyActiveFilter ? (
                    <button type="button" className="pd-btn sm" onClick={resetAllMistakeFilters}>
                      {tr('Сбросить фильтры', 'Clear filters')}
                    </button>
                  ) : mistakeScope === 'cabinet' ? (
                    <button
                      type="button"
                      className="pd-btn sm gold"
                      disabled={syncingCabinet || !connected}
                      onClick={() => void handleSyncCabinet({ force: false, silent: false })}
                    >
                      <RefreshCw size={12} className={syncingCabinet ? 'spin' : undefined} />
                      {tr('Синхр. кабинет', 'Sync Cabinet')}
                    </button>
                  ) : alreadyCheckedAny ? (
                    <button type="button" className="pd-btn sm gold" onClick={() => setWorkspaceMode('study')}>
                      <BookOpen size={12} />
                      {tr('Перейти в Обучение · Споты', 'Open Study · Spots')}
                    </button>
                  ) : null}
                </div>
              </div>
            );
          })()}
        </div>
      ) : (
        <div className="vy-workspace">
          {/* Left: Mistake Cards List (0-ms instant filter & date-sorted!) */}
          <aside className="vy-list-pane" aria-label={tr('Список ошибок Вычитки', 'Vychitka mistakes list')}>
            <div className="vy-list-scroll">
              {visibleMistakes.map((m) => {
                const k = mistakeKey(m);
                const active = selectedMistake ? mistakeKey(selectedMistake) === k : false;
                const dateShort = fmtMistakeDateShort(m.timestamp_utc, lang);
                return (
                  <button
                    key={k}
                    type="button"
                    className={`vy-mistake-row ${active ? 'active' : ''} ${m.reviewed ? 'reviewed' : ''}`}
                    onClick={() => setSelectedKey(k)}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                      <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <CardRow cards={m.hole_cards} width={20} flat tight emptyPlaceholder />
                        <span className="pd-badge" style={{ fontSize: 10 }}>{formatPositionLabel(m.position) || '—'}</span>
                        {m.primary_topic ? (
                          <span className="pd-badge" style={{ fontSize: 10 }}>{m.primary_topic}</span>
                        ) : null}
                      </div>
                      <span className={`bul-zone-pill ${zoneCssClass(m.worst_zone)}`}>
                        {m.worst_zone}
                      </span>
                    </div>

                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, fontSize: 11.5 }}>
                      <span>
                        <span className="faint">{bulochkaStreetLabel(m.primary_street, lang)}:</span>{' '}
                        <b>{bulochkaActionLabel(m.hero_action, lang)}</b>
                        <span className="faint"> → </span>
                        <b style={{ color: 'var(--accent)' }}>
                          {
                            bulochkaConsensusDisplay(
                              findDecisionForCard(m.eval, m.hero_dec_index, m.primary_street),
                              m.models_consensus,
                              lang
                            ).label
                          }
                        </b>
                      </span>
                      <span
                        className="num"
                        style={{
                          fontWeight: 650,
                          color: m.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)',
                        }}
                      >
                        {fmtSignedBb(m.net_bb, 1)}
                      </span>
                    </div>

                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                      {m.board_cards.length > 0 ? (
                        <CardRow cards={m.board_cards.slice(0, 5)} width={16} flat tight />
                      ) : (
                        <span className="faint" style={{ fontSize: 10.5 }}>{tr('Префлоп', 'Preflop')}</span>
                      )}
                      <span className="faint" style={{ fontSize: 10.5, display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        {mistakeScope === 'cabinet' && nickOptions.length >= 2 && m.hero_name ? (
                          <span>{m.hero_name}</span>
                        ) : null}
                        {m.format ? (() => {
                          const bucket = mistakeFormatBucket(m);
                          const isCashCard = bucket === 'cash' || bucket === 'cash_hu';
                          const baseBadge = formatBadgeShort(m.format, lang);
                          const stakes = (m.stakes || m.eval?.stakes || '').trim();
                          const tagText = isCashCard && stakes ? `${baseBadge} ${stakes}` : baseBadge;
                          return (
                            <span
                              className="vy-fmt-tag"
                              data-felt={isCashCard ? 'cash' : feltVariantForFormat(m.format)}
                              title={m.tournament_label || tagText}
                            >
                              {tagText}
                            </span>
                          );
                        })() : null}
                        {dateShort ? <span className="num">{dateShort}</span> : null}
                        {m.has_ask ? (
                          <span
                            className="bul-has-ask-pill"
                            title={tr('Есть ответ Булочки', 'Has Bulochka answer')}
                          >
                            <MessageSquare size={10} />
                          </span>
                        ) : null}
                        {m.starred ? <span style={{ color: 'var(--accent)' }}>★</span> : null}
                        {m.reviewed ? <span style={{ color: 'var(--hero)' }}>✓</span> : null}
                      </span>
                    </div>
                  </button>
                );
              })}
              {visibleMistakes.length < filteredMistakes.length ? (
                <button
                  type="button"
                  className="pd-btn sm hv-rail-loadmore"
                  onClick={() => setVisibleLimit((n) => n + 250)}
                >
                  {tr(
                    `Показать ещё (${fmtInt(visibleMistakes.length)} из ${fmtInt(filteredMistakes.length)})`,
                    `Show more (${fmtInt(visibleMistakes.length)} of ${fmtInt(filteredMistakes.length)})`
                  )}
                </button>
              ) : null}
            </div>
          </aside>

          {/* Right: Live Table Replayer (auto-jumped to exact mistake street/step) + BulochkaHandPanel */}
          <section className="vy-detail-pane">
            <div style={{ display: 'flex', flexDirection: 'column', minWidth: 0, minHeight: 0, borderRight: '1px solid var(--line)' }}>
              {loadingHand && !selectedHand ? (
                <div className="pd-empty" style={{ margin: 'auto' }}>
                  {tr('Загрузка раздачи…', 'Loading hand…')}
                </div>
              ) : selectedHand ? (
                <VisualTableReplayer
                  hand={selectedHand}
                  stepIdx={stepIdx}
                  onStepChange={setStepIdx}
                  unitMode={unitMode}
                  onUnitModeChange={setUnitMode}
                  maskNames={maskNames}
                  onMaskNamesChange={setMaskNames}
                  showTableMeta
                  showHandActions
                  onNotify={onNotify}
                />
              ) : (
                <div className="pd-empty" style={{ margin: 'auto' }}>
                  {tr('Выберите ошибку слева', 'Select a mistake on the left')}
                </div>
              )}
            </div>

            {selectedHand ? (
              <BulochkaHandPanel
                hand={selectedHand}
                dbPath={stableDb || dbKey || null}
                cabinetHandId={selectedMistake?.cabinet_hand_id ?? null}
                targetPlayerId={selectedMistake?.hero_player_id || heroPid}
                aliasId={scopedAliasId ?? null}
                currentStepIdx={stepIdx}
                onSelectStep={setStepIdx}
                bulochkaStatus={bulochkaStatus}
                onMarkMetaChanged={handleMarkMetaOptimistic}
                onBulochkaChanged={() => {
                  onBulochkaChanged();
                }}
                onNotify={onNotify}
              />
            ) : null}
          </section>
        </div>
      )}
        </>
      )}

      {/* Explicit Confirmation Modal before batch Vychitka upload (period, limit, destination & quota protection) */}
      {(() => {
        const handsLeft = acc?.hands_left ?? null;
        const willSend = confirmPreview?.will_send ?? 0;
        const zeroBalance = handsLeft != null && handsLeft <= 0;
        const overQuota = handsLeft != null && willSend > handsLeft;
        const topupTab = recommendVychitkaTopupTab(acc);
        return (
          <Modal
            open={confirmOpen}
            onClose={() => !uploading && setConfirmOpen(false)}
            title={tr('Подтверждение отправки в Вычитку (<20%)', 'Confirm Batch Vychitka Upload (<20%)')}
            size="wide"
            footer={
              <>
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={uploading}
                  onClick={() => setConfirmOpen(false)}
                >
                  {tr('Отмена', 'Cancel')}
                </button>
                {zeroBalance || overQuota ? (
                  <button
                    type="button"
                    className="pd-btn sm"
                    disabled={uploading}
                    onClick={() => openBulochkaTopup(topupTab)}
                  >
                    <ExternalLink size={13} />
                    {tr('Докупить на bulochka.gg', 'Top up on bulochka.gg')}
                  </button>
                ) : null}
                <button
                  type="button"
                  className="pd-btn sm gold"
                  disabled={
                    uploading ||
                    confirmLoading ||
                    !confirmPreview ||
                    willSend === 0 ||
                    zeroBalance ||
                    overQuota
                  }
                  onClick={() => void handleStartUpload()}
                >
                  <Send size={13} />
                  {uploading
                    ? tr('Отправка…', 'Uploading…')
                    : tr(
                        `Отправить ${fmtInt(willSend)} раздач`,
                        `Upload ${fmtInt(willSend)} hands`
                      )}
                </button>
              </>
            }
          >
            <div className="bul-spot-modal">
              <div className="bul-spot-row">
                <div className="bul-spot-field">
                  <span>{tr('Период', 'Period')}</span>
                  <div className="pd-seg sm">
                    {(
                      [
                        { id: '7d', label: tr('7 дн', '7d') },
                        { id: '30d', label: tr('30 дн', '30d') },
                        { id: '90d', label: tr('90 дн', '90d') },
                        { id: 'all', label: tr('Всё время', 'All time') },
                      ] as const
                    ).map((p) => (
                      <button
                        key={p.id}
                        type="button"
                        aria-pressed={confirmPeriod === p.id}
                        disabled={hasPendingSpot || uploading}
                        onClick={() => setConfirmPeriod(p.id)}
                      >
                        {p.label}
                      </button>
                    ))}
                  </div>
                </div>
              </div>

              <BulochkaLimitBar
                label={tr('Сколько новых раздач отправить (1×)', 'How many new hands to upload (1×)')}
                presets={[500, 2000, 5000]}
                allowAll
                allLabel={confirmIncludeSent ? tr('Все подходящие', 'All eligible') : tr('Все новые', 'All new')}
                value={confirmLimit}
                onChange={setConfirmLimit}
                balanceCap={handsLeft}
                maxValue={200_000}
                disabled={uploading}
                rightMeta={
                  confirmPreview
                    ? tr(
                        `новых в периоде: ${fmtInt(confirmPreview.new_to_send)}`,
                        `new in period: ${fmtInt(confirmPreview.new_to_send)}`
                      )
                    : undefined
                }
              />

              {confirmLoading ? (
                <div className="bul-spot-sample-bar">
                  <span className="faint" style={{ fontSize: 12 }}>
                    {tr('Пересчёт выборки…', 'Recalculating preview…')}
                  </span>
                </div>
              ) : confirmPreview ? (
                <BulochkaQuotaNotice
                  available={handsLeft}
                  cost={willSend}
                  unitWord={tr('рук', 'hands')}
                  fitCap={handsLeft != null && handsLeft > 0 ? handsLeft : null}
                  topupTab={topupTab}
                  onFitToBalance={
                    handsLeft != null && handsLeft > 0 ? () => setConfirmLimit(handsLeft) : undefined
                  }
                  extraLeft={
                    <>
                      <span>
                        {tr('Подходят NLH:', 'Eligible NLH:')}{' '}
                        <b>{fmtInt(confirmPreview.eligible_mtt_nlh)}</b>
                        {(confirmPreview.eligible_cash_hands ?? 0) > 0 ? (
                          <span className="faint" style={{ marginLeft: 4 }}>
                            ({`MTT: ${fmtInt(confirmPreview.eligible_mtt_hands ?? 0)} · ${tr('Кэш', 'Cash')}: ${fmtInt(confirmPreview.eligible_cash_hands ?? 0)}`})
                          </span>
                        ) : null}
                      </span>
                      <span>
                        {tr('Уже проверялись:', 'Already sent:')}{' '}
                        <b>{fmtInt(confirmPreview.already_sent)}</b>
                      </span>
                      {confirmPreview.is_cabinet_owner !== false &&
                      (confirmPreview.already_in_cabinet ?? 0) > 0 ? (
                        <span style={{ color: 'var(--hero)' }}>
                          {tr('В кабинете:', 'In cabinet:')}{' '}
                          <b>{fmtInt(confirmPreview.already_in_cabinet ?? 0)}</b>
                        </span>
                      ) : null}
                    </>
                  }
                />
              ) : null}

              {confirmPreview?.known_cards_pct != null && confirmPreview.known_cards_pct < 50 ? (
                <div className="bul-spot-warn">
                  <AlertTriangle size={14} style={{ flexShrink: 0, marginTop: 1 }} />
                  <span>
                    {tr(
                      `Известные карты только в ${confirmPreview.known_cards_pct.toFixed(1)}% рук (майнинг). Попадут только раздачи с известными картами.`,
                      `Only ${confirmPreview.known_cards_pct.toFixed(1)}% of hands have known hole cards (mining sample). Only known-card hands are included.`
                    )}
                  </span>
                </div>
              ) : null}

              <div className="bul-spot-dest-box">
                {confirmPreview?.is_cabinet_owner !== false ? (
                  <div className="faint" style={{ fontSize: 12 }}>
                    {tr(
                      `Игрок: ${subjectLabel}. Раздачи уйдут в ваш кабинет bulochka.gg (ошибки <20%).`,
                      `Subject: ${subjectLabel}. Hands go to your bulochka.gg cabinet (<20% mistakes).`
                    )}
                  </div>
                ) : acc?.coach_mode ? (
                  <label className="bul-spot-field">
                    <span>{tr('Режим тренера — профиль ученика на bulochka.gg', 'Coach Mode — student profile on bulochka.gg')}</span>
                    <input
                      className="pd-input"
                      value={confirmCoachPlayer}
                      onChange={(e) => setConfirmCoachPlayer(e.target.value)}
                      placeholder={tr('Ник ученика (оставьте пустым для своего кабинета)', 'Student profile (empty = own cabinet)')}
                    />
                  </label>
                ) : (
                  <div className="bul-spot-warn">
                    <AlertTriangle size={14} style={{ flexShrink: 0, marginTop: 1 }} />
                    <span>
                      {tr(
                        `Выбран чужой игрок «${subjectLabel}». Без режима тренера найденные ошибки попадут в ваш личный кабинет bulochka.gg.`,
                        `"${subjectLabel}" is not the cabinet owner. Without Coach Mode, detected mistakes will be saved into your own bulochka.gg cabinet.`
                      )}
                    </span>
                  </div>
                )}

                <label className="bul-check-inline" style={{ fontSize: 12 }}>
                  <input
                    type="checkbox"
                    checked={confirmIncludeSent}
                    onChange={(e) => setConfirmIncludeSent(e.target.checked)}
                  />
                  {tr('Включить уже отправлявшиеся ранее раздачи', 'Include previously uploaded hands')}
                </label>
              </div>
            </div>
          </Modal>
        );
      })()}
    </div>
  );
};
