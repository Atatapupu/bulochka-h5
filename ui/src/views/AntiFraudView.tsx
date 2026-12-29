import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, FolderOpen, GitCompare, Play, Save, Search, X } from 'lucide-react';
import { api, ApiError, formatSaveResearchError } from '../api/client';
import type {
  AntiFraudPortraitResponse,
  AntiFraudProfileSummary,
  AntiFraudReason,
  AntiFraudRosterItem,
  AntiFraudRunResponse,
  AntiFraudSimilarityResponse,
  FilterSpec,
  PlayerDto,
  PlayerMarkKind,
  ResearchRunDetail,
  SimilarityPair,
} from '../api/types';
import { useI18n } from '../i18n';
import { cleanPath, fileBasename, filtersStructurallyEqual, fmtDateCompact, fmtInt, fmtNum, fmtPValue, fmtPct, fmtSigned, roomLabel } from '../utils/format';
import { getUiPref, setUiPref, subscribeUiPrefs } from '../utils/uiPrefs';
import { Modal } from '../components/Modal';
import { PdSelect } from '../components/PdSelect';

const ROW_H = 44;

function formatEvidenceNote(note: string, lang: 'ru' | 'en'): string {
  if (lang !== 'ru') return note;
  const m = /^No matching (Action|Miss|Opp) hands for '([^']+)' in active filter \(sample=(\d+)\)$/.exec(
    note.trim()
  );
  if (!m) return note;
  const kindRu = m[1] === 'Action' ? 'Действие' : m[1] === 'Miss' ? 'Пропуск' : 'Ситуация';
  return `Нет подходящих рук (${kindRu}) для «${m[2]}» в текущем фильтре (выборка n=${m[3]})`;
}

function isSyntheticMetaReason(r: AntiFraudReason): boolean {
  const id = (r.rule_id || r.label || '').toLowerCase();
  const thr = (r.threshold || '').toLowerCase();
  return (
    id === 'pass-reduce' ||
    id === 'pass-prove' ||
    id === 'pass-veto' ||
    thr.includes('pass-reduce|pass-prove')
  );
}

function layerLabel(layer: string, lang: 'ru' | 'en'): string {
  const en = lang === 'en';
  switch ((layer || '').toLowerCase()) {
    case 'reduce':
      return en ? 'Reduce' : 'Отбор';
    case 'prove':
      return en ? 'Prove' : 'Подтверждение';
    case 'veto':
      return en ? 'Veto' : 'Вето';
    default:
      return layer;
  }
}

function thresholdLabel(thr: string, lang: 'ru' | 'en'): string {
  const en = lang === 'en';
  const low = (thr || '').trim().toLowerCase();
  if (low === 'info') return en ? 'info' : 'справочно';
  if (low === 'prove') return en ? 'prove rule' : 'критерий подтверждения';
  if (low === 'veto') return en ? 'veto rule' : 'критерий вето';
  if (low === 'reduce') return en ? 'reduce rule' : 'критерий отбора';
  return thr;
}

/** Clarifies backend veto wording so "cleared by veto rule" never reads backwards. */
function normalizeWhyText(why?: string | null): string {
  if (!why) return '';
  return why.replace(/^Снято вето:/i, 'Снят вето-правилом:');
}

function markBadge(mark: string | null | undefined, lang: 'ru' | 'en'): { cls: string; label: string } | null {
  const en = lang === 'en';
  switch ((mark || '').toLowerCase()) {
    case 'review':
      return { cls: 'gold', label: en ? 'Review' : 'На проверке' };
    case 'flagged':
      return { cls: 'red', label: en ? 'Flagged' : 'Подозрение' };
    case 'false':
      return { cls: '', label: en ? 'Cleared' : 'Снято' };
    default:
      return null;
  }
}

/**
 * Unified honest screening status palette (veto = cleared by human-like veto rule -> muted grey, NEVER red!).
 */
function verdictBadge(verdict: AntiFraudRosterItem['verdict'], lang: 'ru' | 'en') {
  const en = lang === 'en';
  switch (verdict) {
    case 'review':
      return { cls: 'gold', label: en ? 'Review' : 'На разбор' };
    case 'watch':
      return { cls: 'blue', label: en ? 'Watch' : 'Наблюдение' };
    case 'vetoed':
      return { cls: '', label: en ? 'Vetoed' : 'Снят (вето)' };
    default:
      return { cls: 'green', label: en ? 'Clear' : 'Чисто' };
  }
}

function similarityFlagRu(flag: string, lang: 'ru' | 'en' = 'ru'): string {
  const en = lang === 'en';
  switch (flag) {
    case 'high_similarity':
      return en ? 'High Similarity' : 'Высокое сходство';
    case 'coseat':
    case 'elevated_coseat':
      return en ? 'Shared Tables' : 'Общие столы';
    case 'account_change':
    case 'temporal_handoff':
      return en ? 'Account Handoff' : 'Смена аккаунта';
    case 'account_change_candidate':
      return en ? 'Account Handoff Candidate' : 'Кандидат на смену аккаунта';
    case 'chipdump':
    case 'h2h_transfer_anomaly':
      return en ? 'H2H Anomaly' : 'Аномалия H2H';
    case 'h2h_constant_transfer':
      return en ? 'Constant H2H Transfer (σ=0)' : 'Постоянный перелив H2H (σ=0)';
    case 'softplay_signal':
      return en ? 'Low H2H Aggression' : 'Низкая агрессия H2H';
    default:
      return flag;
  }
}

function profileMinHands(p?: AntiFraudProfileSummary | null): number {
  if (!p) return 0;
  const alt = (p as AntiFraudProfileSummary & { minHands?: number }).minHands;
  return p.min_hands_default || alt || 0;
}

function parseMinHands(text: string, fallback: number): number {
  const trimmed = text.trim();
  if (!trimmed) return fallback;
  const n = Number(trimmed);
  if (!Number.isFinite(n) || n < 0) return fallback;
  return Math.floor(n);
}

function countCoveredComponents(c: SimilarityPair['components']): number {
  let n = 0;
  if (c.pre_stats != null) n++;
  if (c.pre_ranges != null) n++;
  if (c.open_sizes != null) n++;
  if (c.post_stats != null) n++;
  if (c.post_sizes != null) n++;
  if (c.post_by_hand != null) n++;
  return n;
}

/* ============================================================================
 * 1. Field Screening Panel (Real JSON Profiles: Отбор → Подтверждение → Вето)
 * ============================================================================ */

export interface FieldScreeningPanelProps {
  visible?: boolean;
  dbKey: string;
  dbIdentity?: string;
  filter: FilterSpec | null;
  runFolders?: string[];
  loadedRun?: ResearchRunDetail | null;
  onConsumedLoadedRun?: () => void;
  onSavedRun?: (runId: number) => void;
  onOpenHand: (
    handUid: number,
    handList: number[],
    previews?: undefined,
    targetPlayerId?: number | null,
    pager?: null,
    aliasId?: number | null
  ) => void;
  onInspectSimilarity: (playerId: number, playerName: string) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const FieldScreeningPanel: React.FC<FieldScreeningPanelProps> = ({
  visible = true,
  dbKey,
  dbIdentity,
  filter,
  runFolders = [],
  loadedRun = null,
  onConsumedLoadedRun,
  onSavedRun,
  onOpenHand,
  onInspectSimilarity,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:]*$/, '') : '');
  const [profiles, setProfiles] = useState<AntiFraudProfileSummary[]>([]);
  const [profilesLoaded, setProfilesLoaded] = useState(false);
  const [profileId, setProfileId] = useState<string>('');
  const [customJsonPath, setCustomJsonPath] = useState('');
  const [pickingJson, setPickingJson] = useState(false);
  const [minHandsText, setMinHandsText] = useState('500');
  const minHands = parseMinHands(minHandsText, 500);

  const [runData, setRunData] = useState<AntiFraudRunResponse | null>(null);
  const [running, setRunning] = useState(false);
  const [saving, setSaving] = useState(false);
  const [savedMeta, setSavedMeta] = useState<{
    runId?: number | null;
    title?: string;
    createdAt?: number;
    dbSig?: string | null;
    isStale?: boolean;
  } | null>(null);
  const [computedSnap, setComputedSnap] = useState<{
    profileId: string;
    profileName: string;
    profilePath: string | null;
    minHands: number;
    filter: FilterSpec | null;
    dbUuid: string | null;
    dbSig: string | null;
    effectiveRooms?: string[] | null;
    profileRoomTag?: string | null;
    profileSha256?: string | null;
    profileJson?: Record<string, unknown> | null;
  } | null>(null);
  const [saveModalOpen, setSaveModalOpen] = useState(false);
  const [saveTitle, setSaveTitle] = useState('');
  const [saveFolder, setSaveFolder] = useState('');

  const [search, setSearch] = useState('');
  const [verdictFilter, setVerdictFilter] = useState<string>('all');
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportH, setViewportH] = useState(460);
  const viewportRef = useRef<HTMLDivElement | null>(null);

  const [selectedPlayer, setSelectedPlayer] = useState<AntiFraudRosterItem | null>(null);
  const [markDraft, setMarkDraft] = useState<PlayerMarkKind>('review');
  const [noteDraft, setNoteDraft] = useState('');
  const [showAllEvidence, setShowAllEvidence] = useState(false);
  const [savingMark, setSavingMark] = useState(false);

  useEffect(() => {
    setShowAllEvidence(false);
  }, [selectedPlayer?.player_id]);

  const runAbortRef = useRef<AbortController | null>(null);
  const lastLoadedProfilesDbKeyRef = useRef<string>('');
  const userRanScreeningRef = useRef<boolean>(false);
  const restoredSourceRef = useRef<boolean>(false);
  const customJsonPathRef = useRef<string>('');
  customJsonPathRef.current = customJsonPath;
  const lastAutoRestoreDbRef = useRef<string>('');

  const hydrateScreeningRun = useCallback(
    (
      detail: ResearchRunDetail,
      liveMarks?: Array<{ room: string; player_name: string; mark: string; note: string; allow_ci_fallback?: boolean }>
    ): boolean => {
      const raw = detail.payload as unknown as AntiFraudRunResponse | null;
      if (!raw || !Array.isArray(raw.roster) || !raw.pool_summary) {
        return false;
      }
      userRanScreeningRef.current = true;
      const isAsciiStr = (s: string): boolean => /^[\x00-\x7F]*$/.test(s);
      const toAsciiLower = (s: string): string =>
        s.replace(/[A-Z]/g, (c) => String.fromCharCode(c.charCodeAt(0) + 32));
      const exactMarks = new Map<string, { mark: string; note: string }>();
      const ciMarks = new Map<string, { exactName: string; mark: string; note: string } | null>();
      const rosterCiCounts = new Map<string, number>();
      if (liveMarks) {
        for (const r of raw.roster) {
          if (!isAsciiStr(r.player_name)) continue;
          const k = `${toAsciiLower(r.room)}\0${toAsciiLower(r.player_name)}`;
          rosterCiCounts.set(k, (rosterCiCounts.get(k) ?? 0) + 1);
        }
        for (const m of liveMarks) {
          const roomLower = toAsciiLower(m.room);
          const exactKey = `${roomLower}\0${m.player_name}`;
          if (!exactMarks.has(exactKey)) {
            exactMarks.set(exactKey, { mark: m.mark, note: m.note });
          }
          if (m.allow_ci_fallback === true && isAsciiStr(m.player_name)) {
            const ciKey = `${roomLower}\0${toAsciiLower(m.player_name)}`;
            if (!ciMarks.has(ciKey)) {
              ciMarks.set(ciKey, { exactName: m.player_name, mark: m.mark, note: m.note });
            } else {
              const prev = ciMarks.get(ciKey);
              if (prev && prev.exactName !== m.player_name) {
                ciMarks.set(ciKey, null);
              }
            }
          }
        }
      }
      const overlaidRoster = liveMarks
        ? raw.roster.map((r) => {
            const roomLower = toAsciiLower(r.room);
            const exactHit = exactMarks.get(`${roomLower}\0${r.player_name}`);
            if (exactHit) {
              return { ...r, mark: exactHit.mark, note: exactHit.note };
            }
            if (!isAsciiStr(r.player_name)) {
              return { ...r, mark: null, note: '' };
            }
            const ciKey = `${roomLower}\0${toAsciiLower(r.player_name)}`;
            const ciHit = (rosterCiCounts.get(ciKey) ?? 0) <= 1 ? ciMarks.get(ciKey) : null;
            return ciHit ? { ...r, mark: ciHit.mark, note: ciHit.note } : { ...r, mark: null, note: '' };
          })
        : raw.roster;
      const hydrated: AntiFraudRunResponse = { ...raw, roster: overlaidRoster };
      const p = (detail.params ?? {}) as Record<string, unknown>;
      const restoredPath =
        typeof p.profile_path === 'string' && p.profile_path.trim()
          ? cleanPath(p.profile_path)
          : '';
      restoredSourceRef.current = true;
      if (restoredPath) {
        customJsonPathRef.current = restoredPath;
        setCustomJsonPath(restoredPath);
        setProfileId('');
      } else {
        customJsonPathRef.current = '';
        setCustomJsonPath('');
        if (typeof p.profile_id === 'string' && p.profile_id) {
          setProfileId(p.profile_id);
        } else {
          setProfileId('');
        }
      }
      if (typeof p.min_hands === 'number' && Number.isFinite(p.min_hands) && p.min_hands >= 0) {
        setMinHandsText(String(Math.round(p.min_hands)));
      }
      const restoredFilter =
        p.filter && typeof p.filter === 'object' && !Array.isArray(p.filter)
          ? (p.filter as FilterSpec)
          : null;
      const restoredDbUuid =
        detail.db_uuid ??
        raw.db_uuid ??
        (typeof p.db_uuid === 'string' ? p.db_uuid : null);
      const restoredDbSig =
        detail.db_snapshot_sig ??
        raw.db_snapshot_sig ??
        (typeof p.db_snapshot_sig === 'string' ? p.db_snapshot_sig : null);
      const restoredEffectiveRooms = Array.isArray(p.effective_rooms)
        ? (p.effective_rooms as string[])
        : Array.isArray(raw.effective_rooms)
          ? raw.effective_rooms
          : null;
      const restoredRoomTag =
        typeof p.profile_room_tag === 'string'
          ? p.profile_room_tag
          : typeof raw.profile_room_tag === 'string'
            ? raw.profile_room_tag
            : null;
      const restoredSha256 =
        typeof p.profile_sha256 === 'string' && p.profile_sha256
          ? p.profile_sha256
          : typeof raw.profile_sha256 === 'string' && raw.profile_sha256
            ? raw.profile_sha256
            : null;
      const restoredProfileJson =
        p.profile_json && typeof p.profile_json === 'object' && !Array.isArray(p.profile_json)
          ? (p.profile_json as Record<string, unknown>)
          : raw.profile_json && typeof raw.profile_json === 'object' && !Array.isArray(raw.profile_json)
            ? raw.profile_json
            : null;
      setComputedSnap({
        profileId: typeof p.profile_id === 'string' ? p.profile_id : hydrated.profile_id,
        profileName: typeof p.profile_name === 'string' ? p.profile_name : hydrated.profile_name,
        profilePath: typeof p.profile_path === 'string' && p.profile_path.trim() ? p.profile_path : null,
        minHands:
          typeof p.min_hands === 'number' && Number.isFinite(p.min_hands) && p.min_hands >= 0
            ? Math.round(p.min_hands)
            : 500,
        filter: restoredFilter,
        dbUuid: restoredDbUuid,
        dbSig: restoredDbSig,
        effectiveRooms: restoredEffectiveRooms,
        profileRoomTag: restoredRoomTag,
        profileSha256: restoredSha256,
        profileJson: restoredProfileJson,
      });
      setRunData(hydrated);
      if (hydrated.roster.length > 0) {
        const first = hydrated.roster[0];
        setSelectedPlayer(first);
        setMarkDraft((first.mark as PlayerMarkKind) || 'review');
        setNoteDraft(first.note || '');
      } else {
        setSelectedPlayer(null);
      }
      setSavedMeta({
        runId: detail.run_id,
        title: detail.title,
        createdAt: detail.created_at,
        dbSig: restoredDbSig,
        isStale: detail.is_stale,
      });
      return true;
    },
    []
  );

  useEffect(() => {
    return () => {
      runAbortRef.current?.abort();
      runAbortRef.current = null;
    };
  }, []);

  useEffect(() => {
    if (lastLoadedProfilesDbKeyRef.current !== stableDb) {
      runAbortRef.current?.abort();
      runAbortRef.current = null;
      userRanScreeningRef.current = false;
      restoredSourceRef.current = false;
      customJsonPathRef.current = '';
      setCustomJsonPath('');
      lastAutoRestoreDbRef.current = '';
      setRunData(null);
      setSelectedPlayer(null);
      setSavedMeta(null);
      setComputedSnap(null);
      setSaveModalOpen(false);
      setSaving(false);
      setRunning(false);
      setSearch('');
      setVerdictFilter('all');
      setMarkDraft('review');
      setNoteDraft('');
      setProfilesLoaded(false);
      lastLoadedProfilesDbKeyRef.current = stableDb;
    }
    if (!visible) return;
    if (profilesLoaded && lastLoadedProfilesDbKeyRef.current === stableDb) return;
    const ac = new AbortController();
    api
      .listAntifraudProfiles(ac.signal)
      .then((res) => {
        if (ac.signal.aborted) return;
        setProfiles(res.profiles);
        if (res.profiles.length > 0) {
          const picked = res.profiles.find((p) => p.id === profileId) ?? res.profiles[0];
          if (!userRanScreeningRef.current && !restoredSourceRef.current && !customJsonPathRef.current.trim()) {
            setProfileId(picked.id);
            const defMin = profileMinHands(picked);
            if (defMin > 0) {
              setMinHandsText(String(defMin));
            }
          }
        } else if (!userRanScreeningRef.current && !restoredSourceRef.current && !customJsonPathRef.current.trim()) {
          setProfileId('');
        }
      })
      .catch(() => {
        if (!ac.signal.aborted) setProfiles([]);
      })
      .finally(() => {
        if (!ac.signal.aborted) setProfilesLoaded(true);
      });
    return () => {
      ac.abort();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [stableDb, visible, profilesLoaded]);

  useEffect(() => {
    if (!visible || !stableDb) return;
    if (lastAutoRestoreDbRef.current === stableDb || userRanScreeningRef.current) return;
    if (loadedRun?.kind === 'antifraud_run') return;
    let cancelled = false;
    api
      .listResearch({ kind: 'antifraud_run', limit: 1 })
      .then((listRes) => {
        if (cancelled || userRanScreeningRef.current || listRes.runs.length === 0) return;
        return Promise.all([
          api.getResearchRun(listRes.runs[0].run_id, listRes.current_db_uuid),
          api.listMarks().catch(() => null),
        ]).then(([detail, marksRes]) => {
          if (cancelled || userRanScreeningRef.current) return;
          hydrateScreeningRun(detail, marksRes ? marksRes.marks : undefined);
        });
      })
      .catch(() => {
        // ignore transient auto-restore errors
      })
      .finally(() => {
        if (!cancelled) {
          lastAutoRestoreDbRef.current = stableDb;
        }
      });
    return () => {
      cancelled = true;
    };
  }, [visible, stableDb, loadedRun, hydrateScreeningRun]);

  useEffect(() => {
    if (!loadedRun || loadedRun.kind !== 'antifraud_run') return;
    lastAutoRestoreDbRef.current = stableDb;
    userRanScreeningRef.current = true;
    let cancelled = false;
    api
      .listMarks()
      .catch(() => null)
      .then((marksRes) => {
        if (cancelled) return;
        hydrateScreeningRun(loadedRun, marksRes ? marksRes.marks : undefined);
        onConsumedLoadedRun?.();
      });
    return () => {
      cancelled = true;
    };
  }, [loadedRun, stableDb, hydrateScreeningRun, onConsumedLoadedRun]);

  useEffect(() => {
    const el = viewportRef.current;
    if (!el) return;
    const update = () => setViewportH(el.clientHeight || 460);
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, [Boolean(runData)]);

  const isCustomPath = Boolean(customJsonPath.trim());
  const activeProfile = isCustomPath ? undefined : profiles.find((p) => p.id === profileId);

  const handleRunScreening = async () => {
    const pathArg = customJsonPath.trim();
    if (!profileId && !pathArg) {
      onNotify('bad', tr('Выберите JSON-профиль или укажите путь к файлу профиля', 'Select a JSON profile or enter a profile path'));
      return;
    }
    userRanScreeningRef.current = true;
    runAbortRef.current?.abort();
    const ac = new AbortController();
    runAbortRef.current = ac;
    setRunning(true);
    const snapProfileId = pathArg ? undefined : profileId || undefined;
    const snapProfileName = pathArg
      ? fileBasename(pathArg).replace(/\.json$/i, '') || 'JSON'
      : activeProfile?.name || profileId || 'JSON';
    const snapPath = pathArg || null;
    const snapMinHands = minHands;
    const snapFilter = filter ?? null;
    try {
      const autoTitle = pathArg
        ? undefined
        : tr(
            `Скрининг · ${snapProfileName} (≥${snapMinHands} рук)`,
            `Screening · ${snapProfileName} (≥${snapMinHands} hands)`
          );
      const res = await api.runAntifraud(
        {
          profile_id: snapProfileId || null,
          profile_path: snapPath,
          min_hands: snapMinHands,
          filter: snapFilter,
          save: true,
          title: autoTitle,
        },
        ac.signal
      );
      if (ac.signal.aborted) return;
      setComputedSnap({
        profileId: res.profile_id || snapProfileId || '',
        profileName: res.profile_name || snapProfileName,
        profilePath: snapPath,
        minHands: snapMinHands,
        filter: snapFilter,
        dbUuid: res.db_uuid ?? null,
        dbSig: res.db_snapshot_sig ?? null,
        effectiveRooms: res.effective_rooms ?? null,
        profileRoomTag: res.profile_room_tag ?? null,
        profileSha256: res.profile_sha256 ?? null,
        profileJson: res.profile_json ?? null,
      });
      setRunData(res);
      if (res.roster.length > 0) {
        const first = res.roster[0];
        setSelectedPlayer(first);
        setMarkDraft((first.mark as PlayerMarkKind) || 'review');
        setNoteDraft(first.note || '');
      } else {
        setSelectedPlayer(null);
      }
      setSavedMeta({
        runId: res.saved_run_id ?? null,
        title:
          autoTitle ??
          tr(
            `Скрининг · ${res.profile_name} (≥${snapMinHands} рук)`,
            `Screening · ${res.profile_name} (≥${snapMinHands} hands)`
          ),
        createdAt: Math.floor(Date.now() / 1000),
        dbSig: res.db_snapshot_sig ?? null,
        isStale: false,
      });
      if (res.saved_run_id != null) {
        onSavedRun?.(res.saved_run_id);
      }
      const reviewCnt = res.roster.filter((r) => r.verdict === 'review').length;
      onNotify(
        'good',
        tr(
          `Скрининг завершён за ${Math.round(res.run_ms)} мс: проверено ${res.evaluated_players}, на разбор ${reviewCnt}`,
          `Screening completed in ${Math.round(res.run_ms)} ms: evaluated ${res.evaluated_players}, for review ${reviewCnt}`
        )
      );
    } catch (err: unknown) {
      if (ac.signal.aborted) return;
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка запуска скрининга', 'Screening failed'));
    } finally {
      if (runAbortRef.current === ac) {
        runAbortRef.current = null;
        setRunning(false);
      }
    }
  };

  const openScreeningSaveModal = () => {
    if (!runData) return;
    const snapMin = computedSnap?.minHands ?? minHands;
    setSaveTitle(
      savedMeta?.title?.trim() ||
        tr(
          `Скрининг · ${runData.profile_name} (≥${snapMin} рук)`,
          `Screening · ${runData.profile_name} (≥${snapMin} hands)`
        )
    );
    setSaveModalOpen(true);
  };

  const handleConfirmScreeningSave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!runData || !saveTitle.trim()) return;
    setSaving(true);
    try {
      const saved = await api.saveResearchRun({
        title: saveTitle.trim(),
        kind: 'antifraud_run',
        folder: saveFolder.trim(),
        expected_db_uuid: computedSnap?.dbUuid ?? runData.db_uuid ?? undefined,
        params: {
          profile_id: computedSnap?.profileId ?? runData.profile_id,
          profile_name: computedSnap?.profileName ?? runData.profile_name,
          profile_path: computedSnap ? computedSnap.profilePath : customJsonPath.trim() || null,
          min_hands: computedSnap?.minHands ?? minHands,
          effective_rooms: computedSnap?.effectiveRooms ?? runData.effective_rooms ?? undefined,
          profile_room_tag: computedSnap?.profileRoomTag ?? runData.profile_room_tag ?? undefined,
          profile_sha256: computedSnap?.profileSha256 ?? runData.profile_sha256 ?? undefined,
          profile_json: computedSnap?.profileJson ?? runData.profile_json ?? undefined,
          filter: computedSnap ? computedSnap.filter : (filter ?? null),
          evaluated_players: runData.evaluated_players,
          flagged_for_review: runData.flagged_for_review,
          run_ms: runData.run_ms,
          db_uuid: computedSnap?.dbUuid ?? runData.db_uuid ?? undefined,
          db_snapshot_sig: computedSnap?.dbSig ?? runData.db_snapshot_sig ?? savedMeta?.dbSig ?? null,
        },
        payload: runData as unknown as Record<string, unknown>,
      });
      setSavedMeta((prev) => ({
        runId: saved.run_id,
        title: saved.title,
        createdAt: saved.created_at,
        dbSig: saved.db_snapshot_sig ?? runData.db_snapshot_sig ?? null,
        isStale: saved.is_stale ?? prev?.isStale ?? false,
      }));
      setSaveModalOpen(false);
      onNotify(
        'good',
        tr(
          `Скрининг «${saved.title}» сохранён мгновенно без пересчёта`,
          `Screening "${saved.title}" saved instantly without recomputation`
        )
      );
      onSavedRun?.(saved.run_id);
    } catch (err: unknown) {
      onNotify('bad', formatSaveResearchError(err, tr));
    } finally {
      setSaving(false);
    }
  };

  const handleSaveMark = async () => {
    if (!selectedPlayer) return;
    setSavingMark(true);
    try {
      await api.saveMark({
        room: selectedPlayer.room,
        player_name: selectedPlayer.player_name,
        mark: markDraft,
        note: noteDraft,
      });
      setRunData((prev) =>
        prev
          ? {
              ...prev,
              roster: prev.roster.map((r) =>
                r.player_id === selectedPlayer.player_id
                  ? { ...r, mark: markDraft === 'clear' ? null : markDraft, note: noteDraft }
                  : r
              ),
            }
          : prev
      );
      setSelectedPlayer((p) =>
        p ? { ...p, mark: markDraft === 'clear' ? null : markDraft, note: noteDraft } : p
      );
      onNotify('good', tr(`Пометка для ${selectedPlayer.player_name} сохранена`, `Mark saved for ${selectedPlayer.player_name}`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка сохранения пометки', 'Failed to save mark'));
    } finally {
      setSavingMark(false);
    }
  };

  const verdictCounts = useMemo(() => {
    const counts = { all: 0, review: 0, watch: 0, vetoed: 0, clear: 0 };
    if (!runData) return counts;
    counts.all = runData.roster.length;
    for (const r of runData.roster) {
      counts[r.verdict] = (counts[r.verdict] || 0) + 1;
    }
    return counts;
  }, [runData]);

  const calibrationProfile = useMemo(() => {
    if (runData) {
      if (computedSnap ? computedSnap.profilePath : isCustomPath) return undefined;
      return profiles.find((p) => p.id === (computedSnap?.profileId || runData.profile_id));
    }
    return activeProfile;
  }, [runData, computedSnap, isCustomPath, profiles, activeProfile]);

  // Honest calibration warning banner when room mismatches OR sample < profile.min_hands_default
  const calibrationWarning = useMemo(() => {
    if (!calibrationProfile) return null;
    const profRoom = (calibrationProfile.room || '').toLowerCase();
    const profMin = profileMinHands(calibrationProfile);

    if (!runData) {
      if (profMin > 0 && minHands < profMin) {
        return tr(
          `Профиль откалиброван под ${profRoom ? `${roomLabel(profRoom)} / ` : ''}≥${fmtInt(profMin)} рук; задан порог ${fmtInt(minHands)} рук.`,
          `Profile is calibrated for ${profRoom ? `${roomLabel(profRoom)} / ` : ''}≥${fmtInt(profMin)} hands; threshold is ${fmtInt(minHands)} hands.`
        );
      }
      return null;
    }

    const rosterRooms = Array.from(new Set(runData.roster.map((r) => r.room.toLowerCase())));
    const roomMismatch = Boolean(
      profRoom && rosterRooms.length > 0 && !rosterRooms.includes(profRoom)
    );
    const minObserved = runData.pool_summary.min_hands;
    const maxObserved = runData.pool_summary.max_hands;
    const belowMin = profMin > 0 && ((minObserved != null && minObserved < profMin) || minHands < profMin);

    if (!roomMismatch && !belowMin) return null;
    const roomsStr = rosterRooms.map(roomLabel).join(', ') || tr('нет игроков', 'no players');
    const rangeStr =
      minObserved != null && maxObserved != null
        ? tr(`${fmtInt(minObserved)}–${fmtInt(maxObserved)} рук`, `${fmtInt(minObserved)}–${fmtInt(maxObserved)} hands`)
        : tr(`порог ${fmtInt(minHands)} рук`, `threshold ${fmtInt(minHands)} hands`);
    return tr(
      `Профиль откалиброван под ${profRoom ? `${roomLabel(profRoom)} / ` : ''}≥${fmtInt(profMin)} рук; текущая выборка: ${roomsStr}, ${rangeStr}.`,
      `Profile is calibrated for ${profRoom ? `${roomLabel(profRoom)} / ` : ''}≥${fmtInt(profMin)} hands; current sample: ${roomsStr}, ${rangeStr}.`
    );
  }, [calibrationProfile, minHands, runData, tr]);

  const filteredRoster = useMemo(() => {
    if (!runData) return [];
    const q = search.trim().toLowerCase();
    return runData.roster.filter((r) => {
      if (verdictFilter !== 'all' && r.verdict !== verdictFilter) return false;
      if (q && !r.player_name.toLowerCase().includes(q) && !r.room.toLowerCase().includes(q)) {
        return false;
      }
      return true;
    });
  }, [runData, search, verdictFilter]);

  const totalH = filteredRoster.length * ROW_H;
  const startIdx = Math.max(0, Math.floor(scrollTop / ROW_H) - 6);
  const visibleCount = Math.ceil(viewportH / ROW_H) + 12;
  const endIdx = Math.min(filteredRoster.length, startIdx + visibleCount);
  const visibleSlice = filteredRoster.slice(startIdx, endIdx);

  // Deduplicate reasons sharing identical label (combine layer badges so the same stat never repeats twice!)
  const selectedMergedReasons = useMemo(() => {
    if (!selectedPlayer) return [];
    const real = selectedPlayer.reasons.filter((r) => !isSyntheticMetaReason(r));
    const grouped = new Map<
      string,
      {
        label: string;
        layers: string[];
        observed: number | null;
        thresholds: string[];
        sample: number;
        triggered: boolean;
      }
    >();

    for (const rs of real) {
      const key = rs.label.trim().toLowerCase();
      const layerRu = layerLabel(rs.layer, lang);
      const thrRu = thresholdLabel(rs.threshold, lang);
      const isTriggered =
        rs.passed === true ||
        rs.status === 'matched' ||
        rs.status === 'veto' ||
        /сработало|совпадение/i.test(rs.threshold);

      const existing = grouped.get(key);
      if (existing) {
        if (!existing.layers.includes(layerRu)) existing.layers.push(layerRu);
        if (thrRu && !existing.thresholds.includes(thrRu)) existing.thresholds.push(thrRu);
        if (existing.observed == null && rs.observed != null) existing.observed = rs.observed;
        existing.sample = Math.max(existing.sample, rs.sample);
        if (isTriggered) existing.triggered = true;
      } else {
        grouped.set(key, {
          label: rs.label,
          layers: [layerRu],
          observed: rs.observed,
          thresholds: thrRu ? [thrRu] : [],
          sample: rs.sample,
          triggered: isTriggered,
        });
      }
    }

    return Array.from(grouped.values()).sort((a, b) => Number(b.triggered) - Number(a.triggered));
  }, [selectedPlayer]);

  const profileMinDefault = profileMinHands(calibrationProfile);

  return (
    <div className="af-flex-pane" style={{ gap: 10 }}>
      {/* Compact Profile Runner Bar */}
      <div className="pd-panel" style={{ flex: 'none', padding: '9px 12px', display: 'grid', gridTemplateColumns: 'minmax(0, 1fr)', gap: 8 }}>
        <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
          {profiles.length > 0 ? (
            <div style={{ flex: '1 1 220px', minWidth: 0, maxWidth: '100%' }}>
              <PdSelect
                size="sm"
                fullWidth
                ariaLabel={tr('JSON-профиль скрининга', 'JSON screening profile')}
                value={isCustomPath ? '__custom__' : profileId}
                options={[
                  ...(isCustomPath
                    ? [
                        {
                          value: '__custom__',
                          label: tr(
                            `Свой JSON: ${fileBasename(customJsonPath.trim())}`,
                            `Custom JSON: ${fileBasename(customJsonPath.trim())}`
                          ),
                        },
                      ]
                    : []),
                  ...profiles.map((p) => ({
                    value: p.id,
                    label: p.room ? `${p.name} (${roomLabel(p.room)})` : p.name,
                  })),
                ]}
                onChange={(val) => {
                  if (val === '__custom__') return;
                  restoredSourceRef.current = false;
                  setProfileId(val);
                  customJsonPathRef.current = '';
                  setCustomJsonPath('');
                  const found = profiles.find((p) => p.id === val);
                  const defMin = profileMinHands(found);
                  if (defMin > 0) setMinHandsText(String(defMin));
                }}
              />
            </div>
          ) : (
            <span className="dim" style={{ fontSize: 12.5 }}>
              {profilesLoaded
                ? tr('JSON-профили не найдены — укажите файл профиля:', 'No JSON profiles found — choose a profile file:')
                : tr('Поиск профилей...', 'Loading profiles...')}
            </span>
          )}

          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12.5, color: 'var(--dim)' }}>
            {tr('Мин. рук:', 'Min hands:')}
            <input
              className="pd-input"
              type="number"
              min={0}
              style={{ width: 84, height: 29 }}
              value={minHandsText}
              onChange={(e) => setMinHandsText(e.target.value)}
            />
          </label>

          <button
            type="button"
            className={`pd-btn sm ${customJsonPath.trim() ? 'active' : 'ghost'}`}
            disabled={pickingJson}
            onClick={async () => {
              setPickingJson(true);
              try {
                const res = await api.pickFiles({
                  title: tr('Выбрать JSON-профиль скрининга', 'Select JSON Screening Profile'),
                  multiple: false,
                  filters: [{ name: tr('JSON профили', 'JSON Profiles'), extensions: ['json'] }],
                });
                if (!res.cancelled && res.paths.length > 0) {
                  restoredSourceRef.current = false;
                  const picked = cleanPath(res.paths[0]);
                  customJsonPathRef.current = picked;
                  setCustomJsonPath(picked);
                  setProfileId('');
                }
              } catch (err: unknown) {
                onNotify('bad', err instanceof Error ? err.message : tr('Не удалось открыть диалог выбора JSON', 'Failed to open JSON picker'));
              } finally {
                setPickingJson(false);
              }
            }}
            title={tr('Выбрать свой JSON-профиль в Проводнике Windows', 'Select a JSON profile file')}
          >
            <FolderOpen size={13} />
            {pickingJson ? tr('Выбор...', 'Picking...') : tr('Файл JSON…', 'JSON File…')}
          </button>

          <div style={{ display: 'inline-flex', flexWrap: 'wrap', gap: 6, marginLeft: 'auto', alignItems: 'center' }}>
            {savedMeta ? (
              <span className="pd-badge" data-testid="af-screening-saved-badge" style={{ fontSize: 10.5 }}>
                {tr('Сохранено', 'Saved')}
                {savedMeta.createdAt ? ` · ${fmtDateCompact(savedMeta.createdAt)}` : ''}
              </span>
            ) : null}
            {savedMeta?.isStale ? (
              <span
                className="pd-badge"
                data-testid="af-screening-stale-badge"
                style={{
                  fontSize: 10.5,
                  borderColor: 'rgba(245, 179, 66, 0.55)',
                  color: '#f5b342',
                  background: 'rgba(245, 179, 66, 0.12)',
                }}
              >
                {tr('База обновилась', 'DB updated')}
              </span>
            ) : null}
            {running ? (
              <button
                type="button"
                className="pd-btn sm"
                onClick={() => {
                  runAbortRef.current?.abort();
                  runAbortRef.current = null;
                  setRunning(false);
                }}
                title={tr('Отменить проверку профиля', 'Cancel profile screening')}
              >
                <X size={13} />
                {tr('Отмена', 'Cancel')}
              </button>
            ) : null}
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={running || (!profileId && !customJsonPath.trim())}
              onClick={() => void handleRunScreening()}
            >
              <Play size={13} />
              {running ? tr('Проверка...', 'Running...') : tr('Запустить профиль', 'Run Profile')}
            </button>
            <button
              type="button"
              className="pd-btn sm"
              data-testid="af-screening-save-btn"
              disabled={running || saving || !runData}
              onClick={openScreeningSaveModal}
              title={tr('Сохранить снимок в новую папку/имя без пересчёта', 'Save snapshot under custom title/folder without recomputing')}
            >
              <Save size={13} />
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить как…', 'Save As…')}
            </button>
          </div>
        </div>

        {customJsonPath.trim() || profiles.length === 0 ? (
          <div className="form-inline">
            <input
              className="pd-input mono"
              style={{ flex: '1 1 320px', fontSize: 12 }}
              value={customJsonPath}
              onChange={(e) => {
                const next = e.target.value;
                restoredSourceRef.current = false;
                customJsonPathRef.current = next;
                setCustomJsonPath(next);
                if (next.trim()) setProfileId('');
              }}
              placeholder={tr('Выберите JSON-профиль кнопкой «Файл JSON…» или вставьте путь', 'Choose a JSON profile or paste a path')}
            />
            {customJsonPath.trim() ? (
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => {
                  restoredSourceRef.current = false;
                  customJsonPathRef.current = '';
                  setCustomJsonPath('');
                  if (!profileId && profiles.length > 0) setProfileId(profiles[0].id);
                }}
              >
                {tr('Сбросить', 'Clear')}
              </button>
            ) : null}
          </div>
        ) : activeProfile?.source_path ? (
          <div className="faint" style={{ fontSize: 11.5, overflowWrap: 'anywhere' }}>
            {tr('Отбор → Подтверждение → Вето', 'Reduce → Prove → Veto')} · {cleanPath(activeProfile.source_path)}
          </div>
        ) : null}
      </div>

      {/* Honest Calibration Warning Banner (when room or sample < profile calibration) */}
      {calibrationWarning ? (
        <div
          style={{
            flex: 'none',
            display: 'flex',
            alignItems: 'center',
            gap: 8,
            padding: '7px 12px',
            borderRadius: 9,
            border: '1px solid var(--accent-border)',
            background: 'var(--accent-bg)',
            color: 'var(--accent)',
            fontSize: 12.5,
            fontWeight: 550,
          }}
        >
          <AlertTriangle size={14} style={{ flex: 'none' }} />
          <span>{calibrationWarning}</span>
        </div>
      ) : null}

      {runData && computedSnap && !filtersStructurallyEqual(computedSnap.filter, filter ?? null) ? (
        <div
          data-testid="af-screening-filter-mismatch"
          style={{
            flex: 'none',
            display: 'flex',
            alignItems: 'center',
            gap: 8,
            padding: '7px 12px',
            borderRadius: 9,
            border: '1px solid rgba(245, 179, 66, 0.5)',
            background: 'rgba(245, 179, 66, 0.1)',
            color: '#f5b342',
            fontSize: 12.5,
            fontWeight: 550,
          }}
        >
          <AlertTriangle size={14} style={{ flex: 'none' }} />
          <span>
            {tr(
              'Глобальные фильтры в шапке изменились после этого расчёта — сохранённый отчёт отражает прежний фильтр. Пересчитайте скрининг при необходимости.',
              'Global header filters changed since this screening was computed — saved snapshot keeps the filter used during calculation. Re-run to update.'
            )}
          </span>
        </div>
      ) : null}

      {Number(runData?.roster_truncated_clear) > 0 ? (
        <div
          data-testid="af-screening-truncated-banner"
          style={{
            flex: 'none',
            display: 'flex',
            alignItems: 'center',
            gap: 8,
            padding: '7px 12px',
            borderRadius: 9,
            border: '1px solid var(--line)',
            background: 'var(--bg-2)',
            color: 'var(--dim)',
            fontSize: 12,
          }}
        >
          <span>
            {tr(
              `Сохранены 100% игроков со статусами «На разбор», «Наблюдение», «Снят (вето)» и пометками. Хвост из ${fmtInt(Number(runData?.roster_truncated_clear))} «Чисто»-строк усечён при сохранении (итоги и средние выше — по полному пулу).`,
              `100% of Review, Watch, Vetoed, and marked rows are preserved. ${fmtInt(Number(runData?.roster_truncated_clear))} Clear tail rows were trimmed on storage (totals above reflect the full pool).`
            )}
          </span>
        </div>
      ) : null}

      {/* Virtualized Roster + Player Evidence Drawer (NO duplicate summary chip bar!) */}
      <div className={`af-split ${selectedPlayer ? 'with-detail' : ''}`}>
        <div className="pd-panel scroll-col">
          <div style={{ padding: '7px 10px', borderBottom: '1px solid var(--line)', display: 'flex', flexWrap: 'wrap', gap: 8, alignItems: 'center' }}>
            <div style={{ position: 'relative', flex: '1 1 170px', display: 'flex', alignItems: 'center' }}>
              <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
              <input
                className="pd-input"
                style={{ width: '100%', paddingLeft: 28, height: 28 }}
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                placeholder={tr('Поиск игрока...', 'Search player...')}
              />
            </div>
            <div className="pd-seg">
              {(['all', 'review', 'watch', 'vetoed', 'clear'] as const).map((vf) => (
                <button
                  key={vf}
                  type="button"
                  aria-pressed={verdictFilter === vf}
                  onClick={() => setVerdictFilter(vf)}
                >
                  {vf === 'all'
                    ? `${tr('Все', 'All')} (${verdictCounts.all})`
                    : vf === 'review'
                      ? `${tr('На разбор', 'Review')} (${verdictCounts.review})`
                      : vf === 'watch'
                        ? `${tr('Наблюд.', 'Watch')} (${verdictCounts.watch})`
                        : vf === 'vetoed'
                          ? `${tr('Снят (вето)', 'Vetoed')} (${verdictCounts.vetoed})`
                          : `${tr('Чисто', 'Clear')} (${verdictCounts.clear})`}
                </button>
              ))}
            </div>
          </div>

          <div className="af-virt-head">
            <span>{tr('Игрок / Рум', 'Player / Room')}</span>
            <span className="num">{tr('Рук', 'Hands')}</span>
            <span className="num">VPIP / PFR</span>
            <span className="num">EV bb/100</span>
            <span>{tr('Сигналы слоёв', 'Layer Signals')}</span>
            <span className="num">{tr('Статус', 'Status')}</span>
          </div>

          {!runData ? (
            <div className="pd-empty" style={{ margin: 'auto' }}>
              {profiles.length > 0
                ? tr('Выберите JSON-профиль и нажмите «Запустить профиль» для скрининга поля.', 'Choose a JSON profile and click "Run Profile" to screen the field.')
                : tr('Укажите путь к JSON-профилю и нажмите «Запустить профиль».', 'Select a JSON profile file and click "Run Profile".')}
            </div>
          ) : filteredRoster.length === 0 ? (
            <div className="pd-empty" style={{ margin: 'auto' }}>
              {tr('Нет игроков под выбранный фильтр.', 'No players match this filter.')}
            </div>
          ) : (
            <div
              ref={viewportRef}
              className="af-virt-viewport"
              onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
            >
              <div style={{ height: totalH, position: 'relative' }}>
                {visibleSlice.map((row, i) => {
                  const realIdx = startIdx + i;
                  const vb = verdictBadge(row.verdict, lang);
                  const mb = markBadge(row.mark, lang);
                  const isSel = selectedPlayer?.player_id === row.player_id;
                  const isBelowCalib = profileMinDefault > 0 && row.hands < profileMinDefault;
                  const realReasons = row.reasons.filter((rs) => !isSyntheticMetaReason(rs));
                  const leadReason = realReasons[0];
                  const whyText = normalizeWhyText(row.why);
                  return (
                    <div
                      key={row.player_id}
                      className={`af-virt-row ${isSel ? 'selected' : ''}`}
                      style={{
                        top: realIdx * ROW_H,
                        opacity: isBelowCalib && !isSel ? 0.5 : 1,
                      }}
                      onClick={() => {
                        setSelectedPlayer(row);
                        setMarkDraft((row.mark as PlayerMarkKind) || 'review');
                        setNoteDraft(row.note || '');
                      }}
                    >
                      <div style={{ minWidth: 0 }}>
                        <div style={{ fontWeight: 650, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {row.player_name}
                        </div>
                        <div className="faint" style={{ fontSize: 11 }}>{roomLabel(row.room)}</div>
                      </div>
                      <span
                        className="num"
                        style={isBelowCalib ? { color: 'var(--faint)' } : undefined}
                        title={
                          isBelowCalib
                            ? tr(
                                `Ниже порога калибровки профиля (${fmtInt(profileMinDefault)} рук)`,
                                `Below profile calibration threshold (${fmtInt(profileMinDefault)} hands)`
                              )
                            : undefined
                        }
                      >
                        {fmtInt(row.hands)}
                      </span>
                      <span className="num" style={{ color: 'var(--text)' }}>
                        {fmtPct(row.vpip_pct, 0)} / {fmtPct(row.pfr_pct, 0)}
                      </span>
                      <span
                        className="num"
                        style={{
                          color:
                            row.ev_bb_per_100 == null
                              ? 'var(--faint)'
                              : row.ev_bb_per_100 >= 0
                                ? 'var(--hero)'
                                : 'var(--a-allin)',
                        }}
                      >
                        {fmtSigned(row.ev_bb_per_100, 1)}
                      </span>
                      <span
                        style={{ fontSize: 12.5, color: 'var(--dim)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}
                        title={whyText || undefined}
                      >
                        {whyText
                          ? whyText
                          : leadReason
                            ? `${leadReason.label}: ${fmtNum(leadReason.observed, 1)}`
                            : row.prove_hits > 0
                              ? tr(`Подтверждений: ${row.prove_hits}`, `Prove hits: ${row.prove_hits}`)
                              : tr('Без аномалий', 'No anomalies')}
                      </span>
                      <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                        {mb ? (
                          <span
                            className={`pd-badge ${mb.cls}`}
                            style={{ fontSize: 10.5 }}
                            title={tr(`Пометка аналитика · профиль: ${vb.label}`, `Analyst mark · profile: ${vb.label}`)}
                          >
                            {mb.label}
                          </span>
                        ) : (
                          <span className={`pd-badge ${vb.cls}`} style={{ fontSize: 10.5 }}>
                            {vb.label}
                          </span>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>
          )}

          {/* Compact honest pool footer */}
          {runData ? (
            <div style={{ flexShrink: 0, padding: '6px 12px', borderTop: '1px solid var(--line)', display: 'flex', flexWrap: 'wrap', gap: 10, fontSize: 11.5, color: 'var(--faint)' }}>
              <span className="keep-case">
                {lang === 'en'
                  ? `Mean: ${fmtNum(runData.pool_summary.mean_hands, 0)} hands (σ = ${fmtNum(runData.pool_summary.sigma_hands, 0)}, ${fmtInt(runData.pool_summary.min_hands)}..${fmtInt(runData.pool_summary.max_hands)})`
                  : `Среднее: ${fmtNum(runData.pool_summary.mean_hands, 0)} рук (σ = ${fmtNum(runData.pool_summary.sigma_hands, 0)}, ${fmtInt(runData.pool_summary.min_hands)}..${fmtInt(runData.pool_summary.max_hands)})`}
              </span>
              {runData.pool_summary.n_players > 0 &&
              typeof runData.pool_summary.sigma_hands === 'number' &&
              runData.pool_summary.sigma_hands === 0 ? (
                <span
                  className="pd-badge"
                  data-testid="af-zero-sigma-badge"
                  title={tr(
                    'У всех игроков пула одинаковый разброс или выборка без дисперсии (σ = 0): z-оценки и сравнительные отклонения не применяются (—)',
                    'Zero pool variance (σ = 0): standardized z-deviations are not applicable (—)'
                  )}
                  style={{ fontSize: 10.5 }}
                >
                  {tr('σ = 0 · — (нулевая дисперсия)', 'σ = 0 · — (zero variance)')}
                </span>
              ) : null}
              <span style={{ marginLeft: 'auto' }}>
                {tr('Решение по игроку всегда принимает аналитик.', 'Final verdict always belongs to the human analyst.')}
              </span>
            </div>
          ) : null}
        </div>

        {/* Right Player Evidence & Marks Panel */}
        {selectedPlayer ? (
          <aside className="pd-panel scroll-col">
            <div className="pd-panel-head">
              <div style={{ minWidth: 0 }}>
                <h3 className="pd-panel-title" style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                  {selectedPlayer.player_name}
                </h3>
                <div className="dim" style={{ fontSize: 12 }}>
                  {roomLabel(selectedPlayer.room)} · {fmtInt(selectedPlayer.hands)} {tr('рук', 'hands')} · {tr('Подтверждений:', 'Prove hits:')} {selectedPlayer.prove_hits}
                </div>
              </div>
              <button
                type="button"
                className="pd-btn xs"
                onClick={() => onInspectSimilarity(selectedPlayer.player_id, selectedPlayer.player_name)}
              >
                <GitCompare size={12} />
                {tr('Сходство / Портрет →', 'Clones / Portrait →')}
              </button>
            </div>

            <div className="scroll-body form-grid" style={{ paddingBottom: 28 }}>
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
                <span className={`pd-badge ${selectedPlayer.reduce_passed ? 'gold' : ''}`}>
                  {tr('Отбор:', 'Reduce:')} {selectedPlayer.reduce_passed ? tr('пройден', 'passed') : tr('нет', 'no')}
                </span>
                <span className={`pd-badge ${selectedPlayer.prove_hits > 0 ? 'gold' : ''}`}>
                  {tr('Подтверждение:', 'Prove:')} {selectedPlayer.prove_hits}
                </span>
                <span className="pd-badge">
                  {tr('Вето:', 'Veto:')} {selectedPlayer.veto_triggered ? tr('снят', 'cleared') : tr('нет', 'no')}
                </span>
              </div>

              {selectedPlayer.why ? (
                <div style={{ fontSize: 12.5, color: 'var(--text)', lineHeight: 1.45, background: 'var(--panel-2)', padding: '8px 10px', borderRadius: 8 }}>
                  {normalizeWhyText(selectedPlayer.why)}
                </div>
              ) : null}

              <div className="ins-section" style={{ borderTop: 0, paddingTop: 4 }}>
                <div className="ins-sec-title">{tr('Сигналы по показателям', 'Rule Signals')}</div>
                {selectedMergedReasons.length === 0 ? (
                  <div className="dim" style={{ fontSize: 12.5 }}>{tr('Нет сработавших показателей.', 'No triggered signals.')}</div>
                ) : (
                  selectedMergedReasons.map((rs, idx) => (
                    <div
                      key={idx}
                      style={{
                        padding: '7px 9px',
                        borderRadius: 8,
                        background: 'var(--panel-2)',
                        fontSize: 12.5,
                        display: 'grid',
                        gap: 2,
                        opacity: rs.triggered ? 1 : 0.72,
                      }}
                    >
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                        <b>{rs.label}</b>
                        <span className="pd-badge" style={{ fontSize: 10 }}>
                          {rs.layers.join(' · ')}
                        </span>
                      </div>
                      <div className="dim">
                        {tr('Значение:', 'Value:')} <b style={{ color: 'var(--text)' }}>{fmtNum(rs.observed, 1)}</b> ·{' '}
                        {rs.thresholds.join(' / ')} · n={fmtInt(rs.sample)}
                      </div>
                    </div>
                  ))
                )}
              </div>

              <div className="ins-section">
                <div className="ins-sec-title">
                  {tr('Доказательные раздачи', 'Evidence Hands')} ({selectedPlayer.evidence_hand_uids.length})
                </div>
                {selectedPlayer.evidence_hand_uids.length === 0 ? (
                  selectedPlayer.evidence_note ? (
                    <div className="dim" data-testid="af-evidence-note" style={{ fontSize: 12.5 }}>
                      {formatEvidenceNote(selectedPlayer.evidence_note, lang)}
                    </div>
                  ) : (
                    <div className="dim" style={{ fontSize: 12.5 }}>{tr('Нет привязанных раздач.', 'No linked hands.')}</div>
                  )
                ) : (
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 5 }}>
                    {(showAllEvidence
                      ? selectedPlayer.evidence_hand_uids
                      : selectedPlayer.evidence_hand_uids.slice(0, 30)
                    ).map((uid) => (
                      <button
                        key={uid}
                        type="button"
                        className="pd-btn xs"
                        onClick={() =>
                          onOpenHand(
                            uid,
                            selectedPlayer.evidence_hand_uids,
                            undefined,
                            selectedPlayer.player_id,
                            null,
                            null
                          )
                        }
                      >
                        #{uid}
                      </button>
                    ))}
                    {!showAllEvidence && selectedPlayer.evidence_hand_uids.length > 30 ? (
                      <button
                        type="button"
                        className="pd-btn xs gold"
                        onClick={() => setShowAllEvidence(true)}
                      >
                        +{selectedPlayer.evidence_hand_uids.length - 30} {tr('ещё', 'more')}
                      </button>
                    ) : null}
                  </div>
                )}
              </div>

              <div className="ins-section">
                <div className="ins-sec-title">{tr('Пометка аналитика', 'Analyst Mark')}</div>
                <div className="pd-seg" style={{ width: '100%', display: 'grid', gridTemplateColumns: 'repeat(4, 1fr)' }}>
                  {(['review', 'flagged', 'false', 'clear'] as const).map((mk) => (
                    <button
                      key={mk}
                      type="button"
                      aria-pressed={markDraft === mk}
                      onClick={() => setMarkDraft(mk)}
                    >
                      {mk === 'review'
                        ? tr('Проверка', 'Review')
                        : mk === 'flagged'
                          ? tr('Подозр.', 'Flagged')
                          : mk === 'false'
                            ? tr('Снято', 'Cleared')
                            : tr('Убрать', 'Clear')}
                    </button>
                  ))}
                </div>
                <textarea
                  className="pd-textarea"
                  rows={2}
                  value={noteDraft}
                  onChange={(e) => setNoteDraft(e.target.value)}
                  placeholder={tr('Комментарий по разбору игрока...', 'Analyst review note...')}
                />
                <button
                  type="button"
                  className="pd-btn gold sm"
                  disabled={savingMark}
                  onClick={() => void handleSaveMark()}
                >
                  <Save size={13} />
                  {savingMark ? tr('Сохранение...', 'Saving...') : tr('Сохранить пометку', 'Save Mark')}
                </button>
              </div>
            </div>
          </aside>
        ) : null}
      </div>

      <Modal
        open={saveModalOpen}
        onClose={() => !saving && setSaveModalOpen(false)}
        title={tr('Сохранить отчёт скрининга', 'Save Screening Report')}
      >
        <form onSubmit={(e) => void handleConfirmScreeningSave(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Название', 'Title')}</span>
            <input
              className="pd-input"
              data-testid="af-screening-save-title-input"
              required
              autoFocus
              value={saveTitle}
              onChange={(e) => setSaveTitle(e.target.value)}
            />
          </label>
          <label className="pots-field-col">
            <span>{tr('Папка (через /)', 'Folder (use / for nested)')}</span>
            <input
              className="pd-input"
              list="af-screening-folders"
              value={saveFolder}
              onChange={(e) => setSaveFolder(e.target.value)}
              placeholder={tr('Корень (без папки)', 'Root (no folder)')}
            />
            <datalist id="af-screening-folders">
              {runFolders.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={saving} onClick={() => setSaveModalOpen(false)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="submit"
              className="pd-btn gold"
              data-testid="af-screening-save-confirm"
              disabled={saving || !saveTitle.trim()}
            >
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>
    </div>
  );
};

/* ============================================================================
 * 2. Clone & Pair Similarity Finder (Clear 2-Mode UX + Visual Score Card + Dynamic Portrait)
 * ============================================================================ */

function similarityLevel(
  score: number | null | undefined,
  covered: number,
  lang: 'ru' | 'en'
): { label: string; tone: string } {
  const en = lang === 'en';
  if (score == null || !Number.isFinite(score) || covered < 3) {
    return { label: en ? 'Low data' : 'Мало данных', tone: 'var(--faint)' };
  }
  if (score >= 0.8) return { label: en ? 'Very high similarity' : 'Очень высокое сходство', tone: 'var(--a-allin)' };
  if (score >= 0.65) return { label: en ? 'Elevated similarity' : 'Повышенное сходство', tone: 'var(--accent)' };
  if (score >= 0.45) return { label: en ? 'Moderate similarity' : 'Среднее сходство', tone: 'var(--text)' };
  return { label: en ? 'Distinct profiles' : 'Разные профили', tone: 'var(--dim)' };
}

function portraitGroupLabel(group: string, lang: 'ru' | 'en', groupId?: string): string {
  const id = (groupId || '').trim().toLowerCase();
  if (lang === 'en') {
    if (id === 'preflop') return 'Preflop';
    if (id === 'postflop aggressor') return 'Aggressor';
    if (id === 'postflop defender') return 'Defense';
    if (id === 'vs raise') return 'Facing Raise';
    if (id === 'caller lines') return 'Call Lines';
    if (id === 'overall') return 'Showdown & Summary';
  }
  if (lang !== 'en') return group;
  switch (group.trim().toLowerCase()) {
    case 'префлоп':
      return 'Preflop';
    case 'агрессор':
      return 'Aggressor';
    case 'защита':
      return 'Defense';
    case 'против рейза':
      return 'Facing Raise';
    case 'линии':
      return 'Lines';
    case 'колл-линии':
      return 'Call Lines';
    case 'итог':
      return 'Showdown & Summary';
    default:
      return group;
  }
}

function fmtSimPct(v: number | null | undefined): string {
  if (v == null || !Number.isFinite(v)) return '--';
  return `${Math.round(v * 100)}%`;
}

function stripPctSign(s: string): string {
  return s.endsWith('%') ? s.slice(0, -1) : s;
}

export interface PlayerSimilarityPanelProps {
  visible?: boolean;
  dbKey: string;
  dbIdentity?: string;
  filter: FilterSpec | null;
  runFolders?: string[];
  loadedRun?: ResearchRunDetail | null;
  onConsumedLoadedRun?: () => void;
  onSavedRun?: (runId: number) => void;
  initialPlayerId?: number | null;
  initialPlayerName?: string | null;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const PlayerSimilarityPanel: React.FC<PlayerSimilarityPanelProps> = ({
  visible = true,
  dbKey,
  dbIdentity,
  filter,
  runFolders = [],
  loadedRun = null,
  onConsumedLoadedRun,
  onSavedRun,
  initialPlayerId = null,
  initialPlayerName = null,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:]*$/, '') : '');
  const [mode, setMode] = useState<'pair' | 'scan'>('pair');
  const [players, setPlayers] = useState<PlayerDto[]>([]);
  const [playerAId, setPlayerAId] = useState<string>(initialPlayerId ? String(initialPlayerId) : '');
  const [playerBId, setPlayerBId] = useState<string>('');
  const [scanTargetId, setScanTargetId] = useState<string>('');
  const [minHandsText, setMinHandsText] = useState('100');
  const minHands = parseMinHands(minHandsText, 100);

  const [pairSim, setPairSim] = useState<SimilarityPair | null>(null);
  const [pairSimMs, setPairSimMs] = useState<number | null>(null);
  const [runningPair, setRunningPair] = useState(false);

  const [scanRes, setScanRes] = useState<AntiFraudSimilarityResponse | null>(null);
  const [scanLimit, setScanLimit] = useState<60 | 120 | 200>(60);
  const [pairSearch, setPairSearch] = useState('');
  const [pairFilterShared, setPairFilterShared] = useState(false);
  const [pairFilterH2h, setPairFilterH2h] = useState(false);
  const [runningScan, setRunningScan] = useState(false);
  const [showExtraCols, setShowExtraCols] = useState(false);
  const [selectedScanPair, setSelectedScanPair] = useState<SimilarityPair | null>(null);

  // Draggable vertical splitter between "Найденные пары" and "Портрет 102 статов"
  const splitBoxRef = useRef<HTMLDivElement | null>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  const [draggingSplit, setDraggingSplit] = useState(false);
  const [scanTopPct, setScanTopPct] = useState<number>(() => {
    const pref = Number(getUiPref<unknown>('antifraud_sim_split_pct', NaN));
    if (Number.isFinite(pref) && pref >= 20 && pref <= 78) return pref;
    try {
      const saved = Number(window.localStorage.getItem('h2n5:sim-scan-split-pct'));
      if (Number.isFinite(saved) && saved >= 20 && saved <= 78) return saved;
    } catch {
      // ignore storage errors
    }
    return 46;
  });

  useEffect(() => {
    return () => {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
    };
  }, []);

  useEffect(() => {
    return subscribeUiPrefs(() => {
      const pref = Number(getUiPref<unknown>('antifraud_sim_split_pct', NaN));
      if (Number.isFinite(pref) && pref >= 20 && pref <= 78) setScanTopPct(pref);
    });
  }, []);

  const startDragSplit = (e: React.PointerEvent<HTMLDivElement>) => {
    e.preventDefault();
    const box = splitBoxRef.current;
    if (!box) return;
    dragCleanupRef.current?.();
    setDraggingSplit(true);
    const updateFromY = (clientY: number) => {
      const rect = box.getBoundingClientRect();
      if (rect.height <= 80) return;
      const rawPct = ((clientY - rect.top) / rect.height) * 100;
      const clamped = Math.max(20, Math.min(78, Math.round(rawPct * 10) / 10));
      setScanTopPct(clamped);
    };
    updateFromY(e.clientY);
    const onMove = (ev: PointerEvent) => updateFromY(ev.clientY);
    const cleanup = () => {
      dragCleanupRef.current = null;
      setDraggingSplit(false);
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', cleanup);
      window.removeEventListener('pointercancel', cleanup);
    };
    dragCleanupRef.current = cleanup;
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', cleanup);
    window.addEventListener('pointercancel', cleanup);
  };

  useEffect(() => {
    setUiPref('antifraud_sim_split_pct', scanTopPct);
    try {
      window.localStorage.setItem('h2n5:sim-scan-split-pct', String(scanTopPct));
    } catch {
      // ignore storage errors
    }
  }, [scanTopPct]);

  const [portraitA, setPortraitA] = useState<AntiFraudPortraitResponse | null>(null);
  const [portraitB, setPortraitB] = useState<AntiFraudPortraitResponse | null>(null);
  const [loadingPortraits, setLoadingPortraits] = useState(false);
  const [onlyDivergent, setOnlyDivergent] = useState(false);
  const [playerQuery, setPlayerQuery] = useState('');
  const [savedRestoreChecked, setSavedRestoreChecked] = useState(false);
  const [saving, setSaving] = useState(false);
  const [savedMeta, setSavedMeta] = useState<{
    runId?: number | null;
    title?: string;
    createdAt?: number;
    dbSig?: string | null;
    isStale?: boolean;
  } | null>(null);
  const [scanSnap, setScanSnap] = useState<{
    minHands: number;
    scanLimit: number;
    focusPlayerId: number | null;
    filter: FilterSpec | null;
    dbUuid: string | null;
    dbSig: string | null;
  } | null>(null);
  const [saveModalOpen, setSaveModalOpen] = useState(false);
  const [saveTitle, setSaveTitle] = useState('');
  const [saveFolder, setSaveFolder] = useState('');

  const scanAbortRef = useRef<AbortController | null>(null);
  const pairAbortRef = useRef<AbortController | null>(null);
  const portraitAbortRef = useRef<AbortController | null>(null);
  const userScannedRef = useRef<boolean>(false);
  const lastAutoRestoreDbRef = useRef<string>('');
  const lastPlayersKeyRef = useRef<string>('');
  const lastPairKeyRef = useRef<string>('');
  const lastPortraitKeyRef = useRef<string>('');

  const hydrateSimilarityRun = useCallback(
    (detail: ResearchRunDetail, switchToScan = true): boolean => {
      const raw = detail.payload as unknown as AntiFraudSimilarityResponse | null;
      if (!raw || typeof raw.players_compared !== 'number' || !Array.isArray(raw.pairs)) {
        return false;
      }
      userScannedRef.current = true;
      const p = (detail.params ?? {}) as Record<string, unknown>;
      if (typeof p.min_hands === 'number' && Number.isFinite(p.min_hands) && p.min_hands >= 0) {
        setMinHandsText(String(Math.round(p.min_hands)));
      }
      if (p.scan_limit === 200 || p.scan_limit === 120 || p.scan_limit === 60) {
        setScanLimit(p.scan_limit);
      }
      if (typeof p.focus_player_id === 'number' && p.focus_player_id > 0) {
        setScanTargetId(String(p.focus_player_id));
      } else if (p.focus_player_id === null) {
        setScanTargetId('');
      }
      const targetId = typeof p.focus_player_id === 'number' ? p.focus_player_id : null;
      const restoredLimit = p.scan_limit === 200 || p.scan_limit === 120 || p.scan_limit === 60 ? p.scan_limit : 120;
      const restoredMinHands =
        typeof p.min_hands === 'number' && Number.isFinite(p.min_hands) && p.min_hands >= 0
          ? Math.round(p.min_hands)
          : 100;
      const restoredFilter =
        p.filter && typeof p.filter === 'object' && !Array.isArray(p.filter)
          ? (p.filter as FilterSpec)
          : null;
      const restoredDbUuid =
        detail.db_uuid ??
        raw.db_uuid ??
        (typeof p.db_uuid === 'string' ? p.db_uuid : null);
      const restoredDbSig =
        detail.db_snapshot_sig ??
        raw.db_snapshot_sig ??
        (typeof p.db_snapshot_sig === 'string' ? p.db_snapshot_sig : null);
      setScanSnap({
        minHands: restoredMinHands,
        scanLimit: restoredLimit,
        focusPlayerId: targetId,
        filter: restoredFilter,
        dbUuid: restoredDbUuid,
        dbSig: restoredDbSig,
      });
      const filtered = (targetId
        ? raw.pairs.filter((pair) => pair.player_a_id === targetId || pair.player_b_id === targetId)
        : [...raw.pairs]
      ).sort((a, b) => {
        const relA = countCoveredComponents(a.components) >= 3 ? 1 : 0;
        const relB = countCoveredComponents(b.components) >= 3 ? 1 : 0;
        if (relA !== relB) return relB - relA;
        return (b.overall_similarity ?? -1) - (a.overall_similarity ?? -1);
      });
      setScanRes(raw);
      setSelectedScanPair(filtered[0] ?? null);
      if (switchToScan) {
        setMode('scan');
      }
      setSavedMeta({
        runId: detail.run_id,
        title: detail.title,
        createdAt: detail.created_at,
        dbSig: restoredDbSig,
        isStale: detail.is_stale,
      });
      return true;
    },
    []
  );

  useEffect(() => {
    scanAbortRef.current?.abort();
    scanAbortRef.current = null;
    pairAbortRef.current?.abort();
    pairAbortRef.current = null;
    portraitAbortRef.current?.abort();
    portraitAbortRef.current = null;
    userScannedRef.current = false;
    lastAutoRestoreDbRef.current = '';
    lastPlayersKeyRef.current = '';
    lastPairKeyRef.current = '';
    lastPortraitKeyRef.current = '';
    setSavedRestoreChecked(false);
    setSavedMeta(null);
    setScanSnap(null);
    setSaveModalOpen(false);
    setSaving(false);
    setScanRes(null);
    setSelectedScanPair(null);
    setPairSim(null);
    setPairSimMs(null);
    setPortraitA(null);
    setPortraitB(null);
    setRunningScan(false);
    setRunningPair(false);
    setLoadingPortraits(false);
    setPlayerQuery('');
    setPairSearch('');
    setPairFilterShared(false);
    setPairFilterH2h(false);
    setPlayerAId(initialPlayerId ? String(initialPlayerId) : '');
    setPlayerBId('');
    setScanTargetId('');
    return () => {
      scanAbortRef.current?.abort();
      scanAbortRef.current = null;
      pairAbortRef.current?.abort();
      pairAbortRef.current = null;
      portraitAbortRef.current?.abort();
      portraitAbortRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [stableDb]);

  // Restore latest saved Clones & Links scan before permitting auto-scan
  useEffect(() => {
    if (!visible || !stableDb) return;
    if (lastAutoRestoreDbRef.current === stableDb) return;
    if (loadedRun?.kind === 'antifraud_similarity') {
      lastAutoRestoreDbRef.current = stableDb;
      setSavedRestoreChecked(true);
      return;
    }
    let cancelled = false;
    api
      .listResearch({ kind: 'antifraud_similarity', limit: 1 })
      .then((listRes) => {
        if (cancelled || userScannedRef.current || listRes.runs.length === 0) return;
        return api.getResearchRun(listRes.runs[0].run_id, listRes.current_db_uuid).then((detail) => {
          if (cancelled || userScannedRef.current) return;
          hydrateSimilarityRun(detail, !initialPlayerId);
        });
      })
      .catch(() => {
        // ignore transient auto-restore errors
      })
      .finally(() => {
        if (!cancelled) {
          lastAutoRestoreDbRef.current = stableDb;
          setSavedRestoreChecked(true);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [visible, stableDb, loadedRun, initialPlayerId, hydrateSimilarityRun]);

  useEffect(() => {
    if (!loadedRun || loadedRun.kind !== 'antifraud_similarity') return;
    lastAutoRestoreDbRef.current = stableDb;
    userScannedRef.current = true;
    setSavedRestoreChecked(true);
    hydrateSimilarityRun(loadedRun, true);
    onConsumedLoadedRun?.();
  }, [loadedRun, stableDb, hydrateSimilarityRun, onConsumedLoadedRun]);

  // Live server-side player search across ALL players in DB (no 150-player blind spot!)
  useEffect(() => {
    if (!visible || !dbKey) return;
    const selectedIds = [
      playerAId,
      playerBId,
      scanTargetId,
      initialPlayerId ? String(initialPlayerId) : '',
    ].filter((v, i, arr) => /^\d+$/.test(v) && Number(v) > 0 && arr.indexOf(v) === i);
    const key = `${dbKey}|${playerQuery.trim()}|${selectedIds.join(',')}`;
    if (lastPlayersKeyRef.current === key) return;
    const ac = new AbortController();
    const id = window.setTimeout(() => {
      lastPlayersKeyRef.current = key;
      api
        .listPlayers({ q: playerQuery.trim() || undefined, limit: 150, sort: 'hands' }, ac.signal)
        .then(async (res) => {
          if (ac.signal.aborted) return;
          const seen = new Set(res.players.map((p) => p.player_id));
          const missingIds = selectedIds
            .map((v) => Number(v))
            .filter((pid) => Number.isFinite(pid) && pid > 0 && !seen.has(pid));
          let fetchedSelected: PlayerDto[] = [];
          if (missingIds.length > 0) {
            const extra = await Promise.all(
              missingIds.map((pid) =>
                api
                  .listPlayers({ player_id: pid, limit: 1 }, ac.signal)
                  .then((r) => r.players[0] ?? null)
                  .catch(() => null)
              )
            );
            if (ac.signal.aborted) return;
            fetchedSelected = extra.filter((p): p is PlayerDto => p !== null);
          }
          const fetchedIds = new Set(fetchedSelected.map((p) => p.player_id));
          setPlayers((prev) => {
            // Refresh selected options outside the search slice; keep previous only if lookup returned empty
            const keep = prev.filter(
              (p) =>
                !seen.has(p.player_id) &&
                !fetchedIds.has(p.player_id) &&
                (String(p.player_id) === playerAId ||
                  String(p.player_id) === playerBId ||
                  String(p.player_id) === scanTargetId ||
                  (initialPlayerId ? p.player_id === initialPlayerId : false))
            );
            return [...res.players, ...fetchedSelected, ...keep];
          });
          if (!playerQuery.trim() && res.players.length >= 2) {
            const firstId = String(initialPlayerId || res.players[0].player_id);
            setPlayerAId((prev) => prev || firstId);
            setPlayerBId((prev) => {
              if (prev) return prev;
              const other = res.players.find((p) => String(p.player_id) !== firstId);
              return other ? String(other.player_id) : '';
            });
          }
        })
        .catch(() => {
          if (!ac.signal.aborted && !playerQuery.trim()) setPlayers([]);
        });
    }, playerQuery.trim() ? 160 : 0);
    return () => {
      window.clearTimeout(id);
      ac.abort();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dbKey, initialPlayerId, playerQuery, visible, playerAId, playerBId, scanTargetId]);

  useEffect(() => {
    if (initialPlayerId) {
      setMode('pair');
      setPlayerAId(String(initialPlayerId));
    }
  }, [initialPlayerId]);

  // Active pair IDs depending on mode
  const activeIdA = mode === 'pair' ? Number(playerAId) || null : selectedScanPair?.player_a_id ?? null;
  const activeIdB = mode === 'pair' ? Number(playerBId) || null : selectedScanPair?.player_b_id ?? null;

  // Auto-compute 6-component pair similarity whenever Player A & B change in Pair mode
  useEffect(() => {
    if (mode !== 'pair') {
      pairAbortRef.current?.abort();
      pairAbortRef.current = null;
      setRunningPair(false);
      return;
    }
    if (!visible || !dbKey || !savedRestoreChecked) return;
    const idA = Number(playerAId) || null;
    const idB = Number(playerBId) || null;
    if (!idA || !idB || idA === idB) {
      pairAbortRef.current?.abort();
      pairAbortRef.current = null;
      lastPairKeyRef.current = '';
      setRunningPair(false);
      setPairSim(null);
      return;
    }
    const pairKey = `${dbKey}|${idA}|${idB}|${JSON.stringify(filter ?? null)}`;
    if (lastPairKeyRef.current === pairKey) return;
    lastPairKeyRef.current = pairKey;
    pairAbortRef.current?.abort();
    const ac = new AbortController();
    pairAbortRef.current = ac;
    setRunningPair(true);
    api
      .runSimilarity(
        {
          player_ids: [idA, idB],
          min_hands: 1,
          top_pairs: 5,
          include_detectors: true,
          filter,
        },
        ac.signal
      )
      .then((res) => {
        if (ac.signal.aborted) return;
        setPairSim(res.pairs[0] ?? null);
        setPairSimMs(res.run_ms);
      })
      .catch((err: unknown) => {
        if (!ac.signal.aborted) {
          onNotify('bad', err instanceof Error ? err.message : tr('Ошибка сравнения пары', 'Pair comparison failed'));
        }
      })
      .finally(() => {
        if (pairAbortRef.current === ac) {
          pairAbortRef.current = null;
          setRunningPair(false);
        }
      });
  }, [visible, dbKey, savedRestoreChecked, mode, playerAId, playerBId, filter, onNotify, tr]);

  // Auto-load portraits for the currently active pair (works in BOTH Pair & Scan modes!)
  useEffect(() => {
    if (!visible || !dbKey) return;
    if (!activeIdA || !activeIdB || activeIdA === activeIdB) {
      portraitAbortRef.current?.abort();
      portraitAbortRef.current = null;
      lastPortraitKeyRef.current = '';
      setLoadingPortraits(false);
      setPortraitA(null);
      setPortraitB(null);
      return;
    }
    const portraitKey = `${dbKey}|${activeIdA}|${activeIdB}|${JSON.stringify(filter ?? null)}`;
    if (lastPortraitKeyRef.current === portraitKey) return;
    lastPortraitKeyRef.current = portraitKey;
    portraitAbortRef.current?.abort();
    const ac = new AbortController();
    portraitAbortRef.current = ac;
    setLoadingPortraits(true);
    Promise.all([
      api.getAntifraudPortrait(activeIdA, filter, ac.signal).catch(() => null),
      api.getAntifraudPortrait(activeIdB, filter, ac.signal).catch(() => null),
    ])
      .then(([pA, pB]) => {
        if (!ac.signal.aborted) {
          setPortraitA(pA);
          setPortraitB(pB);
        }
      })
      .finally(() => {
        if (portraitAbortRef.current === ac) {
          portraitAbortRef.current = null;
          setLoadingPortraits(false);
        }
      });
  }, [visible, dbKey, activeIdA, activeIdB, filter]);

  const handleScanClones = async () => {
    userScannedRef.current = true;
    scanAbortRef.current?.abort();
    const ac = new AbortController();
    scanAbortRef.current = ac;
    setRunningScan(true);
    const snapMinHands = minHands;
    const snapScanLimit = scanLimit;
    const snapFilter = filter ?? null;
    const targetId = Number(scanTargetId) || null;
    try {
      // Fetch unfiltered top-N players by hands so search query NEVER silently truncates Clone Scan!
      const topRes = await api
        .listPlayers({ limit: snapScanLimit, sort: 'hands' }, ac.signal)
        .catch((err: unknown) => {
          if (err instanceof ApiError && err.status === 409) throw err;
          return { players: players.slice(0, snapScanLimit), total: players.length };
        });
      if (ac.signal.aborted) return;
      const topPool = topRes.players.map((p) => p.player_id);
      if (targetId && !topPool.includes(targetId)) topPool.unshift(targetId);
      const res = await api.runSimilarity(
        {
          player_ids: topPool.length ? topPool : undefined,
          min_hands: snapMinHands,
          top_pairs: 200,
          include_detectors: true,
          filter: snapFilter,
          save: true,
          scan_limit: snapScanLimit,
          focus_player_id: targetId,
        },
        ac.signal
      );
      if (ac.signal.aborted) return;
      setScanSnap({
        minHands: snapMinHands,
        scanLimit: snapScanLimit,
        focusPlayerId: targetId,
        filter: snapFilter,
        dbUuid: res.db_uuid ?? null,
        dbSig: res.db_snapshot_sig ?? null,
      });
      setScanRes(res);
      const filtered = (targetId
        ? res.pairs.filter((p) => p.player_a_id === targetId || p.player_b_id === targetId)
        : [...res.pairs]
      ).sort((a, b) => {
        const relA = countCoveredComponents(a.components) >= 3 ? 1 : 0;
        const relB = countCoveredComponents(b.components) >= 3 ? 1 : 0;
        if (relA !== relB) return relB - relA;
        return (b.overall_similarity ?? -1) - (a.overall_similarity ?? -1);
      });
      setSelectedScanPair(filtered[0] ?? null);
      setSavedMeta({
        runId: res.saved_run_id ?? null,
        createdAt: Math.floor(Date.now() / 1000),
        dbSig: res.db_snapshot_sig ?? null,
        isStale: false,
      });
      if (res.saved_run_id != null) {
        onSavedRun?.(res.saved_run_id);
      }
      onNotify(
        'good',
        tr(
          `Найдено пар: ${filtered.length} за ${Math.round(res.run_ms)} мс`,
          `Found ${filtered.length} pairs in ${Math.round(res.run_ms)} ms`
        )
      );
    } catch (err: unknown) {
      if (ac.signal.aborted) return;
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка поиска двойников', 'Failed to scan clones'));
    } finally {
      if (scanAbortRef.current === ac) {
        scanAbortRef.current = null;
        setRunningScan(false);
      }
    }
  };

  const openSimilaritySaveModal = () => {
    if (!scanRes) return;
    setSaveTitle(
      savedMeta?.title?.trim() ||
        tr(
          `Клоны и связи · ${scanRes.players_compared} игроков (${scanRes.pairs.length} пар)`,
          `Clones & Links · ${scanRes.players_compared} players (${scanRes.pairs.length} pairs)`
        )
    );
    setSaveModalOpen(true);
  };

  const handleConfirmSimilaritySave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!scanRes || !saveTitle.trim()) return;
    setSaving(true);
    try {
      const saved = await api.saveResearchRun({
        title: saveTitle.trim(),
        kind: 'antifraud_similarity',
        folder: saveFolder.trim(),
        expected_db_uuid: scanSnap?.dbUuid ?? scanRes.db_uuid ?? undefined,
        params: {
          min_hands: scanSnap?.minHands ?? minHands,
          top_pairs: 200,
          scan_limit: scanSnap?.scanLimit ?? scanLimit,
          focus_player_id: scanSnap ? scanSnap.focusPlayerId : Number(scanTargetId) || null,
          players_compared: scanRes.players_compared,
          include_detectors: true,
          filter: scanSnap ? scanSnap.filter : (filter ?? null),
          run_ms: scanRes.run_ms,
          db_uuid: scanSnap?.dbUuid ?? scanRes.db_uuid ?? undefined,
          db_snapshot_sig: scanSnap?.dbSig ?? scanRes.db_snapshot_sig ?? savedMeta?.dbSig ?? null,
        },
        payload: scanRes as unknown as Record<string, unknown>,
      });
      setSavedMeta((prev) => ({
        runId: saved.run_id,
        title: saved.title,
        createdAt: saved.created_at,
        dbSig: saved.db_snapshot_sig ?? scanRes.db_snapshot_sig ?? null,
        isStale: saved.is_stale ?? prev?.isStale ?? false,
      }));
      setSaveModalOpen(false);
      onNotify(
        'good',
        tr(
          `Скан клонов «${saved.title}» сохранён мгновенно без пересчёта`,
          `Clone scan "${saved.title}" saved instantly without recomputation`
        )
      );
      onSavedRun?.(saved.run_id);
    } catch (err: unknown) {
      onNotify('bad', formatSaveResearchError(err, tr));
    } finally {
      setSaving(false);
    }
  };

  // Auto-run clone scan once when user switches to "Найти двойников" and hasn't restored/scanned yet
  useEffect(() => {
    if (!visible || !savedRestoreChecked || loadedRun?.kind === 'antifraud_similarity') return;
    if (mode === 'scan' && !scanRes && !runningScan && players.length >= 2 && !userScannedRef.current) {
      void handleScanClones();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mode, players.length, visible, savedRestoreChecked, loadedRun, scanRes, runningScan]);

  const playerOptions = useMemo(() => {
    const opts = players.map((p) => ({
      value: String(p.player_id),
      label: `${p.name} (${roomLabel(p.room)}, ${fmtInt(p.hands)})`,
    }));
    const ensureOption = (idStr: string, fallbackName?: string | null) => {
      if (!idStr || opts.some((o) => o.value === idStr)) return;
      if (portraitA && String(portraitA.player_id) === idStr) {
        opts.unshift({
          value: idStr,
          label: `${portraitA.player_name} (${roomLabel(portraitA.room)}, ${fmtInt(portraitA.hands)})`,
        });
        return;
      }
      if (portraitB && String(portraitB.player_id) === idStr) {
        opts.unshift({
          value: idStr,
          label: `${portraitB.player_name} (${roomLabel(portraitB.room)}, ${fmtInt(portraitB.hands)})`,
        });
        return;
      }
      opts.unshift({
        value: idStr,
        label: fallbackName ? `${fallbackName} (#${idStr})` : `#${idStr}`,
      });
    };
    if (initialPlayerId) {
      ensureOption(String(initialPlayerId), initialPlayerName);
    }
    ensureOption(playerAId, initialPlayerId && String(initialPlayerId) === playerAId ? initialPlayerName : null);
    ensureOption(playerBId, null);
    ensureOption(scanTargetId, null);
    return opts;
  }, [players, initialPlayerId, initialPlayerName, playerAId, playerBId, scanTargetId, portraitA, portraitB]);

  const scanTargetOptions = useMemo(
    () => [
      {
        value: '',
        label: tr(`Все пары (топ-${scanLimit} по рукам)`, `All Pairs (Top ${scanLimit} by hands)`),
      },
      ...playerOptions,
    ],
    [playerOptions, scanLimit, tr]
  );

  const visibleScanPairs = useMemo(() => {
    if (!scanRes) return [];
    const targetId = Number(scanTargetId) || null;
    const pq = pairSearch.trim().toLowerCase();
    const base = scanRes.pairs.filter((p) => {
      if (targetId && p.player_a_id !== targetId && p.player_b_id !== targetId) return false;
      if (pairFilterShared && !((p.shared_tables ?? 0) > 0 || p.flags.some((f) => f === 'coseat' || f === 'elevated_coseat'))) {
        return false;
      }
      if (pairFilterH2h && !p.flags.some((f) => f === 'chipdump' || f === 'h2h_transfer_anomaly' || f === 'h2h_constant_transfer')) {
        return false;
      }
      if (pq) {
        const hay = `${p.player_a_name} ${p.player_b_name}`.toLowerCase();
        if (!hay.includes(pq)) return false;
      }
      return true;
    });
    // Always rank reliable pairs (covered >= 3 axes) above low-coverage 1/6 noise!
    return [...base].sort((a, b) => {
      const relA = countCoveredComponents(a.components) >= 3 ? 1 : 0;
      const relB = countCoveredComponents(b.components) >= 3 ? 1 : 0;
      if (relA !== relB) return relB - relA;
      return (b.overall_similarity ?? -1) - (a.overall_similarity ?? -1);
    });
  }, [scanRes, scanTargetId, pairSearch, pairFilterShared, pairFilterH2h]);

  // Keep selectedScanPair strictly in sync with visibleScanPairs (never show a stale portrait!)
  useEffect(() => {
    if (mode !== 'scan') return;
    if (visibleScanPairs.length === 0) {
      if (selectedScanPair !== null) setSelectedScanPair(null);
      return;
    }
    const stillExists =
      selectedScanPair != null &&
      visibleScanPairs.some(
        (p) =>
          p.player_a_id === selectedScanPair.player_a_id &&
          p.player_b_id === selectedScanPair.player_b_id
      );
    if (!stillExists) {
      setSelectedScanPair(visibleScanPairs[0]);
    }
  }, [mode, visibleScanPairs, selectedScanPair]);

  const comparisonGroups = useMemo(() => {
    if (!portraitA || !portraitB) return [];
    const mapB = new Map<string, AntiFraudPortraitResponse['groups'][number]['cubes'][number]>();
    for (const g of portraitB.groups) {
      for (const c of g.cubes) mapB.set(c.stat_id, c);
    }
    return portraitA.groups
      .map((grp) => {
        const rows = grp.cubes
          .map((cA) => {
            const cB = mapB.get(cA.stat_id) ?? null;
            const delta = cA.value != null && cB?.value != null ? cA.value - cB.value : null;
            const lowSampleA = cA.opps < 15;
            const lowSampleB = (cB?.opps ?? 0) < 15;
            const lowSampleEither = lowSampleA || lowSampleB;
            return { cA, cB, delta, lowSampleA, lowSampleB, lowSampleEither };
          })
          .filter((row) => row.cA.opps > 0 || (row.cB?.opps ?? 0) > 0)
          // Exclude low-sample noise (n < 15 on either player) from "Различия (|Δ| ≥ 5)" and keep zero-opp stats (including RFI HU without HU hands) hidden!
          .filter((row) =>
            !onlyDivergent
              ? true
              : !row.lowSampleEither && row.delta != null && Math.abs(row.delta) >= 5
          );
        return { group: grp.group, group_id: grp.group_id, rows };
      })
      .filter((g) => g.rows.length > 0);
  }, [portraitA, portraitB, onlyDivergent]);

  const portraitAxisCount = useMemo(
    () => (portraitA ? portraitA.groups.reduce((n, g) => n + g.cubes.length, 0) : 0),
    [portraitA]
  );

  const activeSimCard: SimilarityPair | null = (() => {
    if (mode !== 'pair') return selectedScanPair;
    if (!pairSim || !activeIdA || !activeIdB || activeIdA === activeIdB) return null;
    if (pairSim.player_a_id === activeIdA && pairSim.player_b_id === activeIdB) {
      return pairSim;
    }
    if (pairSim.player_a_id === activeIdB && pairSim.player_b_id === activeIdA) {
      return {
        ...pairSim,
        player_a_id: pairSim.player_b_id,
        player_a_name: pairSim.player_b_name,
        player_b_id: pairSim.player_a_id,
        player_b_name: pairSim.player_a_name,
        h2h_net_a_to_b_bb:
          pairSim.h2h_net_a_to_b_bb == null
            ? null
            : pairSim.h2h_net_a_to_b_bb === 0
              ? 0
              : -pairSim.h2h_net_a_to_b_bb,
      };
    }
    return null;
  })();
  const activeCovered = activeSimCard ? countCoveredComponents(activeSimCard.components) : 0;
  const simVerdict = similarityLevel(activeSimCard?.overall_similarity, activeCovered, lang);

  const componentBars = activeSimCard
    ? [
        { key: 'pre_stats', label: tr('Префлоп статы', 'Preflop stats'), val: activeSimCard.components.pre_stats },
        { key: 'pre_ranges', label: tr('Спектры рук', 'Hand ranges'), val: activeSimCard.components.pre_ranges },
        { key: 'open_sizes', label: tr('Сайзинги опена', 'Open sizings'), val: activeSimCard.components.open_sizes },
        { key: 'post_stats', label: tr('Постфлоп статы', 'Postflop stats'), val: activeSimCard.components.post_stats },
        { key: 'post_sizes', label: tr('Сайзинги постфлоп', 'Postflop sizings'), val: activeSimCard.components.post_sizes },
        { key: 'post_by_hand', label: tr('Сила рук постфлоп', 'Postflop hand strength'), val: activeSimCard.components.post_by_hand },
      ]
    : [];

  return (
    <div className="af-flex-pane" style={{ gap: 10 }}>
      {/* Crystal-Clear Single-Purpose Top Bar (ONE explicit mode switch, ZERO competing buttons!) */}
      <div className="pd-panel" style={{ flex: 'none', padding: '9px 12px', display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 10 }}>
        <div className="pd-seg" role="group" aria-label={tr('Режим анализа сходства', 'Similarity analysis mode')}>
          <button type="button" aria-pressed={mode === 'pair'} onClick={() => setMode('pair')}>
            {tr('Сравнить 2 игроков', 'Compare 2 Players')}
          </button>
          <button type="button" aria-pressed={mode === 'scan'} onClick={() => setMode('scan')}>
            {tr('Найти двойников в базе', 'Scan Clones in DB')}
          </button>
        </div>

        {mode === 'pair' ? (
          <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8, flex: '1 1 auto' }}>
            <div style={{ position: 'relative', display: 'inline-flex', alignItems: 'center', width: 175 }}>
              <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)', pointerEvents: 'none' }} />
              <input
                className="pd-input"
                data-testid="sim-player-search"
                style={{ width: '100%', paddingLeft: 28, paddingRight: playerQuery ? 24 : 8, height: 29 }}
                value={playerQuery}
                onChange={(e) => setPlayerQuery(e.target.value)}
                placeholder={tr('Найти ник в базе...', 'Find nick in DB...')}
              />
              {playerQuery ? (
                <button
                  type="button"
                  className="pd-btn xs ghost icon-only"
                  style={{ position: 'absolute', right: 2 }}
                  aria-label={tr('Очистить поиск игрока', 'Clear player search')}
                  onClick={() => setPlayerQuery('')}
                >
                  <X size={11} />
                </button>
              ) : null}
            </div>
            <PdSelect
              size="sm"
              testId="sim-player-a-select"
              ariaLabel={tr('Игрок A', 'Player A')}
              style={{ width: 230 }}
              value={playerAId}
              options={playerOptions.length ? playerOptions : [{ value: '', label: tr('Нет игроков', 'No players') }]}
              onChange={setPlayerAId}
            />
            <span className="dim" style={{ fontWeight: 700, fontSize: 12 }}>vs</span>
            <PdSelect
              size="sm"
              testId="sim-player-b-select"
              ariaLabel={tr('Игрок B', 'Player B')}
              style={{ width: 230 }}
              value={playerBId}
              options={playerOptions.length ? playerOptions : [{ value: '', label: tr('Нет игроков', 'No players') }]}
              onChange={setPlayerBId}
            />
            {runningPair ? <span className="pop-eval-dot" title={tr('Расчёт сходства...', 'Computing similarity...')} /> : null}
            {pairSimMs != null && !runningPair ? (
              <span className="faint" style={{ fontSize: 11.5, marginLeft: 'auto' }}>
                {tr('Обновляется автоматически', 'Auto-updates')} · {Math.round(pairSimMs)} {tr('мс', 'ms')}
              </span>
            ) : null}
          </div>
        ) : (
          <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8, flex: '1 1 auto' }}>
            <div style={{ position: 'relative', display: 'inline-flex', alignItems: 'center', width: 175 }}>
              <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)', pointerEvents: 'none' }} />
              <input
                className="pd-input"
                data-testid="sim-scan-player-search"
                style={{ width: '100%', paddingLeft: 28, paddingRight: playerQuery ? 24 : 8, height: 29 }}
                value={playerQuery}
                onChange={(e) => setPlayerQuery(e.target.value)}
                placeholder={tr('Найти ник в базе...', 'Find nick in DB...')}
              />
              {playerQuery ? (
                <button
                  type="button"
                  className="pd-btn xs ghost icon-only"
                  style={{ position: 'absolute', right: 2 }}
                  aria-label={tr('Очистить поиск игрока', 'Clear player search')}
                  onClick={() => setPlayerQuery('')}
                >
                  <X size={11} />
                </button>
              ) : null}
            </div>
            <PdSelect
              size="sm"
              testId="sim-scan-scope-select"
              ariaLabel={tr('Область поиска', 'Scan scope')}
              style={{ width: 245 }}
              value={scanTargetId}
              options={scanTargetOptions}
              onChange={setScanTargetId}
            />
            <PdSelect<string>
              size="sm"
              testId="sim-scan-limit-select"
              ariaLabel={tr('Охват игроков для скана', 'Top players limit')}
              style={{ width: 115 }}
              value={String(scanLimit)}
              options={[
                { value: '60', label: tr('Топ 60', 'Top 60') },
                { value: '120', label: tr('Топ 120', 'Top 120') },
                { value: '200', label: tr('Топ 200', 'Top 200') },
              ]}
              onChange={(v) => setScanLimit(v === '200' ? 200 : v === '120' ? 120 : 60)}
            />
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, color: 'var(--dim)' }}>
              {tr('Мин. рук:', 'Min hands:')}
              <input
                className="pd-input"
                type="number"
                min={0}
                style={{ width: 76, height: 29 }}
                value={minHandsText}
                onChange={(e) => setMinHandsText(e.target.value)}
              />
            </label>
            <div style={{ display: 'inline-flex', flexWrap: 'wrap', gap: 6, marginLeft: 'auto', alignItems: 'center' }}>
              {savedMeta ? (
                <span className="pd-badge" data-testid="af-similarity-saved-badge" style={{ fontSize: 10.5 }}>
                  {tr('Сохранено', 'Saved')}
                  {savedMeta.createdAt ? ` · ${fmtDateCompact(savedMeta.createdAt)}` : ''}
                </span>
              ) : null}
              {scanRes && scanSnap && !filtersStructurallyEqual(scanSnap.filter, filter ?? null) ? (
                <span
                  className="pd-badge"
                  data-testid="af-similarity-filter-mismatch"
                  title={tr(
                    'Фильтр в шапке изменился после запуска скана клонов — сохранение фиксирует исходный фильтр расчёта',
                    'Header filter changed since clone scan was run — saving keeps the original computed filter'
                  )}
                  style={{
                    fontSize: 10.5,
                    borderColor: 'rgba(245, 179, 66, 0.55)',
                    color: '#f5b342',
                    background: 'rgba(245, 179, 66, 0.12)',
                  }}
                >
                  {tr('Фильтр изменён', 'Filter changed')}
                </span>
              ) : null}
              {savedMeta?.isStale ? (
                <span
                  className="pd-badge"
                  data-testid="af-similarity-stale-badge"
                  style={{
                    fontSize: 10.5,
                    borderColor: 'rgba(245, 179, 66, 0.55)',
                    color: '#f5b342',
                    background: 'rgba(245, 179, 66, 0.12)',
                  }}
                >
                  {tr('База обновилась', 'DB updated')}
                </span>
              ) : null}
              {runningScan ? (
                <button
                  type="button"
                  className="pd-btn sm"
                  onClick={() => {
                    scanAbortRef.current?.abort();
                    scanAbortRef.current = null;
                    setRunningScan(false);
                  }}
                  title={tr('Отменить поиск двойников', 'Cancel clone scan')}
                >
                  <X size={13} />
                  {tr('Отмена', 'Cancel')}
                </button>
              ) : null}
              <button
                type="button"
                className="pd-btn sm gold"
                disabled={runningScan}
                onClick={() => void handleScanClones()}
              >
                <Play size={13} />
                {runningScan ? tr('Поиск...', 'Scanning...') : tr('Запустить скан', 'Run Scan')}
              </button>
              <button
                type="button"
                className="pd-btn sm"
                data-testid="af-similarity-save-btn"
                disabled={runningScan || saving || !scanRes}
                onClick={openSimilaritySaveModal}
                title={tr('Сохранить снимок в новую папку/имя без пересчёта', 'Save snapshot under custom title/folder without recomputing')}
              >
                <Save size={13} />
                {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить как…', 'Save As…')}
              </button>
            </div>
          </div>
        )}
      </div>

      {/* MODE 1: Compact Visual 6-Axis Similarity Score Card (replaces 1-row empty void!) */}
      {mode === 'pair' && activeSimCard ? (
        <div className="pd-panel sim-score-card">
          <div className="sim-score-left">
            <span className="sim-score-kicker">{tr('Индекс сходства', 'Similarity Index')}</span>
            <div className="sim-score-big" style={{ color: simVerdict.tone }}>
              {fmtSimPct(activeSimCard.overall_similarity)}
            </div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
              <span className="sim-score-verdict" style={{ color: simVerdict.tone }}>
                {simVerdict.label}
              </span>
              <span className={`pd-badge ${activeCovered >= 4 ? 'green' : activeCovered >= 3 ? 'gold' : ''}`}>
                {activeCovered} {tr('из 6 осей', 'of 6 axes')}
              </span>
            </div>
          </div>

          <div className="sim-axes-grid">
            {componentBars.map((b) => {
              const pct = b.val != null && Number.isFinite(b.val) ? Math.round(b.val * 100) : null;
              return (
                <div key={b.key} className="sim-axis-row">
                  <span className="sim-axis-lbl">{b.label}</span>
                  <div className="sim-axis-track">
                    {pct != null ? (
                      <div
                        className="sim-axis-fill"
                        style={{
                          width: `${Math.max(4, Math.min(100, pct))}%`,
                          background:
                            pct >= 80
                              ? 'var(--a-allin)'
                              : pct >= 60
                                ? 'var(--accent)'
                                : 'rgba(138, 179, 255, 0.72)',
                        }}
                      />
                    ) : null}
                  </div>
                  <span className="sim-axis-val num">{pct != null ? `${pct}%` : '--'}</span>
                </div>
              );
            })}
          </div>

          <div className="sim-meta-col">
            <div className="sim-meta-line">
              <span className="faint">{tr('Общие столы', 'Shared tables')}</span>
              <b>{fmtInt(activeSimCard.shared_tables)}</b>
            </div>
            <div className="sim-meta-line">
              <span className="faint">{tr('Пересечение дат', 'Date overlap')}</span>
              <b>{fmtPct(activeSimCard.temporal_overlap_pct, 0)}</b>
            </div>
            <div className="sim-meta-line">
              <span className="faint">H2H (A → B)</span>
              <b>
                {activeSimCard.h2h_net_a_to_b_bb == null
                  ? '--'
                  : `${fmtSigned(activeSimCard.h2h_net_a_to_b_bb, 1, ' bb')}${activeSimCard.h2h_hands != null ? ` (n=${fmtInt(activeSimCard.h2h_hands)})` : ''}`}
              </b>
            </div>
            {activeSimCard.h2h_transfer_std_dev_bb != null ||
            activeSimCard.h2h_z_score != null ||
            activeSimCard.h2h_p_value != null ? (
              <div className="sim-meta-line" data-testid="sim-h2h-stats">
                <span className="faint">H2H σ / z / p</span>
                <b className="num" style={{ whiteSpace: 'nowrap' }}>
                  σ={fmtNum(activeSimCard.h2h_transfer_std_dev_bb, 1)} · z={fmtNum(activeSimCard.h2h_z_score, 2)} · p={fmtPValue(activeSimCard.h2h_p_value)}
                </b>
              </div>
            ) : null}
            {activeSimCard.h2h_constant_transfer ? (
              <div className="sim-meta-line" data-testid="sim-h2h-constant-note">
                <span className="pd-badge gold" style={{ fontSize: 10 }}>
                  {tr('Постоянный перелив H2H (σ=0)', 'Constant H2H Transfer (σ=0)')}
                </span>
              </div>
            ) : null}
            {(() => {
              const visibleFlags = activeSimCard.flags.filter(
                (f) => !(activeSimCard.h2h_constant_transfer && f === 'h2h_constant_transfer')
              );
              return visibleFlags.length > 0 ? (
                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 2 }}>
                  {visibleFlags.map((f) => (
                    <span key={f} className="pd-badge gold" style={{ fontSize: 10 }}>
                      {similarityFlagRu(f, lang)}
                    </span>
                  ))}
                </div>
              ) : null;
            })()}
          </div>
        </div>
      ) : null}

      {/* MODE 2: Resizable Split (Ranked Clone Pairs + Full-Width Portrait) */}
      <div
        ref={splitBoxRef}
        className={`sim-scan-split ${draggingSplit ? 'dragging' : ''}`}
      >
      {mode === 'scan' ? (
        <>
        <section
          className="pd-panel scroll-col sim-scan-top"
          style={{ flex: `0 0 ${scanTopPct}%`, minHeight: 140 }}
        >
          <div className="pd-panel-head" style={{ gap: 8, flexWrap: 'wrap' }}>
            <h3 className="pd-panel-title">
              {tr('Найденные пары', 'Found Pairs')} ({visibleScanPairs.length}
              {scanRes && visibleScanPairs.length !== scanRes.pairs.length ? ` / ${scanRes.pairs.length}` : ''})
              <span className="faint" style={{ fontSize: 11.5, fontWeight: 400, marginLeft: 8 }}>
                {tr('кликните строку для разбора портрета ниже', 'click a row to inspect portrait below')}
              </span>
            </h3>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', marginLeft: 'auto' }}>
              <div style={{ position: 'relative', display: 'inline-flex', alignItems: 'center', width: 160 }}>
                <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                <input
                  className="pd-input xs"
                  data-testid="sim-pairs-search"
                  style={{ width: '100%', paddingLeft: 24, height: 26 }}
                  value={pairSearch}
                  onChange={(e) => setPairSearch(e.target.value)}
                  placeholder={tr('Ник в таблице…', 'Filter pairs…')}
                />
              </div>
              <button
                type="button"
                className={`pd-btn xs ${pairFilterShared ? 'active' : 'ghost'}`}
                aria-pressed={pairFilterShared}
                onClick={() => setPairFilterShared((v) => !v)}
              >
                {tr('Общие столы', 'Shared Tables')}
              </button>
              <button
                type="button"
                className={`pd-btn xs ${pairFilterH2h ? 'active' : 'ghost'}`}
                aria-pressed={pairFilterH2h}
                onClick={() => setPairFilterH2h((v) => !v)}
              >
                {tr('Аномалия H2H', 'H2H Anomaly')}
              </button>
              <button
                type="button"
                className={`pd-btn xs ${showExtraCols ? 'active' : 'ghost'}`}
                aria-pressed={showExtraCols}
                onClick={() => setShowExtraCols((v) => !v)}
              >
                {tr('Детали', 'Details')}
              </button>
              {scanRes ? (
                <span className="dim" style={{ fontSize: 11.5 }}>{Math.round(scanRes.run_ms)} {tr('мс', 'ms')}</span>
              ) : null}
            </div>
          </div>
          <div className="scroll-body" style={{ padding: 0 }}>
            {runningScan ? (
              <div className="pd-empty">{tr('Поиск похожих профилей по базе...', 'Scanning database for similar profiles...')}</div>
            ) : visibleScanPairs.length === 0 ? (
              <div className="pd-empty">
                {tr(
                  `Нет пар, прошедших порог ${fmtInt(minHands)} рук. Снизьте «Мин. рук» и нажмите «Запустить скан».`,
                  `No pairs met the ${fmtInt(minHands)} hands threshold. Lower Min hands and click Run Scan.`
                )}
              </div>
            ) : (
              <div className="pd-table-wrap">
                <table className="pd-table sim-pairs-table">
                  <thead>
                    <tr>
                      <th>{tr('Игрок A ↔ Игрок B', 'Player A ↔ Player B')}</th>
                      <th className="num">{tr('Сходство', 'Similarity')}</th>
                      <th className="num">{tr('Оси', 'Axes')}</th>
                      <th className="num">{tr('Префлоп', 'Preflop')}</th>
                      <th className="num">{tr('Спектры', 'Ranges')}</th>
                      <th className="num">{tr('Опен', 'Open')}</th>
                      <th className="num">{tr('Постфлоп', 'Postflop')}</th>
                      <th className="num">{tr('Сайз. пост', 'Post Size')}</th>
                      <th className="num">{tr('Хэнд-пост', 'Hand-Post')}</th>
                      {showExtraCols ? (
                        <>
                          <th className="num">χ² p</th>
                          <th className="num">{tr('Столы', 'Tables')}</th>
                          <th className="num">{tr('Даты', 'Dates')}</th>
                          <th className="num">H2H bb</th>
                        </>
                      ) : null}
                      <th>{tr('Сигналы', 'Signals')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {visibleScanPairs.map((pair, idx) => {
                      const cov = countCoveredComponents(pair.components);
                      const isSel =
                        selectedScanPair?.player_a_id === pair.player_a_id &&
                        selectedScanPair?.player_b_id === pair.player_b_id;
                      const lowCov = cov < 3;
                      return (
                        <tr
                          key={idx}
                          className={`clickable ${isSel ? 'selected' : ''}`}
                          onClick={() => setSelectedScanPair(pair)}
                        >
                          <td style={{ fontWeight: 650, whiteSpace: 'nowrap' }}>
                            {pair.player_a_name} <span className="faint">↔</span> {pair.player_b_name}
                          </td>
                          <td
                            className="num"
                            style={{
                              fontWeight: 750,
                              color: lowCov
                                ? 'var(--faint)'
                                : (pair.overall_similarity ?? 0) >= 0.8
                                  ? 'var(--a-allin)'
                                  : 'var(--accent)',
                            }}
                          >
                            {fmtSimPct(pair.overall_similarity)}
                          </td>
                          <td className="num">
                            <span className={`pd-badge ${cov >= 4 ? 'green' : cov >= 3 ? 'gold' : ''}`} style={{ fontSize: 10.5 }}>
                              {cov}/6
                            </span>
                          </td>
                          <td className="num">{fmtSimPct(pair.components.pre_stats)}</td>
                          <td className="num">{fmtSimPct(pair.components.pre_ranges)}</td>
                          <td className="num">{fmtSimPct(pair.components.open_sizes)}</td>
                          <td className="num">{fmtSimPct(pair.components.post_stats)}</td>
                          <td className="num">{fmtSimPct(pair.components.post_sizes)}</td>
                          <td className="num">{fmtSimPct(pair.components.post_by_hand)}</td>
                          {showExtraCols ? (
                            <>
                              <td className="num">{fmtPValue(pair.chi2_p_value)}</td>
                              <td className="num">{fmtInt(pair.shared_tables)}</td>
                              <td className="num">{fmtPct(pair.temporal_overlap_pct, 0)}</td>
                              <td
                                className="num"
                                title={
                                  pair.h2h_hands != null
                                    ? `H2H n=${pair.h2h_hands}, σ=${fmtNum(pair.h2h_transfer_std_dev_bb, 1)}, z=${fmtNum(pair.h2h_z_score, 2)}, p=${fmtPValue(pair.h2h_p_value)}`
                                    : undefined
                                }
                              >
                                {fmtSigned(pair.h2h_net_a_to_b_bb, 1)}
                                {pair.h2h_constant_transfer ? (
                                  <span className="faint" style={{ marginLeft: 4, fontSize: 10 }}>
                                    (σ=0)
                                  </span>
                                ) : pair.h2h_z_score != null ? (
                                  <span className="faint" style={{ marginLeft: 4, fontSize: 10 }}>
                                    (z={fmtNum(pair.h2h_z_score, 1)})
                                  </span>
                                ) : null}
                              </td>
                            </>
                          ) : null}
                          <td>
                            {(() => {
                              const honestFlags = pair.flags.filter(
                                (f) => !(lowCov && f === 'high_similarity')
                              );
                              if (honestFlags.length > 0) {
                                return honestFlags.map((f) => (
                                  <span key={f} className="pd-badge gold" style={{ fontSize: 10, marginRight: 4 }}>
                                    {similarityFlagRu(f, lang)}
                                  </span>
                                ));
                              }
                              return (
                                <span className="faint" style={{ fontSize: 11 }}>
                                  {lowCov ? tr('мало данных', 'low data') : '--'}
                                </span>
                              );
                            })()}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        </section>

        <div
          className={`sim-splitter ${draggingSplit ? 'active' : ''}`}
          role="separator"
          aria-orientation="horizontal"
          aria-label={tr('Изменить высоту списка пар и портрета', 'Resize pairs list and portrait panels')}
          title={tr('Потяните вверх или вниз, чтобы изменить пропорцию панелей (двойной клик — сброс)', 'Drag up or down to resize panels (double-click to reset)')}
          onPointerDown={startDragSplit}
          onDoubleClick={() => setScanTopPct(46)}
        >
          <span className="sim-splitter-grip" aria-hidden="true" />
        </div>
        </>
      ) : null}

      {/* Full-Width 2-Column Portrait Comparison (ZERO empty right half!) */}
      <section className="pd-panel scroll-col" style={{ flex: '1 1 0', minHeight: 150 }}>
        <div className="pd-panel-head">
          <h3 className="pd-panel-title">
            {portraitA && portraitB
              ? `${tr(`Портрет (${portraitAxisCount} статов)`, `${portraitAxisCount}-Stat Portrait`)}: ${portraitA.player_name} (${fmtInt(portraitA.hands)}) vs ${portraitB.player_name} (${fmtInt(portraitB.hands)})`
              : tr('Детальный разбор статов', 'Detailed Stat Portrait')}
          </h3>
          {portraitA && portraitB ? (
            <div className="pd-seg">
              <button
                type="button"
                aria-pressed={onlyDivergent}
                onClick={() => setOnlyDivergent(true)}
              >
                {tr('Различия (|Δ| ≥ 5)', 'Differences (|Δ| ≥ 5)')}
              </button>
              <button
                type="button"
                aria-pressed={!onlyDivergent}
                onClick={() => setOnlyDivergent(false)}
              >
                {tr('Все с данными', 'All with Data')}
              </button>
            </div>
          ) : null}
        </div>

        <div className="scroll-body">
          {loadingPortraits ? (
            <div className="pd-empty">{tr('Загрузка портрета статов...', 'Loading stat portrait...')}</div>
          ) : !portraitA || !portraitB ? (
            <div className="pd-empty">
              {mode === 'pair'
                ? tr('Выберите двух разных игроков сверху — сравнение рассчитается автоматически.', 'Pick two different players above — comparison updates automatically.')
                : tr('Выберите пару из списка выше, чтобы сравнить все показатели портрета.', 'Click a pair above to inspect all portrait stats.')}
            </div>
          ) : comparisonGroups.length === 0 ? (
            <div className="pd-empty">{tr('Нет различий ≥ 5 — переключите на «Все с данными».', 'No differences ≥ 5 — switch to "All with Data".')}</div>
          ) : (
            <div className="sim-portrait-grid">
              {comparisonGroups.map((grp) => (
                <div key={grp.group} className="sim-group-card">
                  <div className="sim-group-title">{portraitGroupLabel(grp.group, lang, grp.group_id)}</div>
                  <div className="pd-table-wrap">
                    <table className="pd-table">
                      <thead>
                        <tr>
                          <th>{tr('Показатель', 'Stat')}</th>
                          <th className="num">{portraitA.player_name}</th>
                          <th className="num">{portraitB.player_name}</th>
                          <th className="num">Δ</th>
                        </tr>
                      </thead>
                      <tbody>
                        {grp.rows.map(({ cA, cB, delta, lowSampleA, lowSampleB, lowSampleEither }) => (
                          <tr key={cA.stat_id}>
                            <td style={{ fontWeight: 560 }}>{cA.label}</td>
                            <td
                              className="num"
                              style={{ opacity: lowSampleA ? 0.48 : 1 }}
                              title={lowSampleA ? `${tr('Малая выборка:', 'Small sample:')} n=${cA.opps}` : undefined}
                            >
                              <span className={cA.no_data ? 'no-data' : undefined} style={{ fontWeight: 650 }}>
                                {stripPctSign(cA.display)}
                              </span>{' '}
                              <span className="faint" style={{ fontSize: 10.5 }}>({fmtInt(cA.opps)})</span>
                            </td>
                            <td
                              className="num"
                              style={{ opacity: lowSampleB ? 0.48 : 1 }}
                              title={lowSampleB && cB ? `${tr('Малая выборка:', 'Small sample:')} n=${cB.opps}` : undefined}
                            >
                              <span className={!cB || cB.no_data ? 'no-data' : undefined} style={{ fontWeight: 650 }}>
                                {cB ? stripPctSign(cB.display) : '--'}
                              </span>{' '}
                              {cB ? <span className="faint" style={{ fontSize: 10.5 }}>({fmtInt(cB.opps)})</span> : null}
                            </td>
                            <td
                              className="num"
                              style={{
                                fontWeight: lowSampleEither ? 500 : 700,
                                opacity: lowSampleEither ? 0.48 : 1,
                                color:
                                  delta == null || lowSampleEither
                                    ? 'var(--faint)'
                                    : Math.abs(delta) >= 12
                                      ? 'var(--a-allin)'
                                      : Math.abs(delta) >= 5
                                        ? 'var(--accent)'
                                        : 'var(--dim)',
                              }}
                              title={
                                lowSampleEither
                                  ? tr('Малая выборка (n < 15) — расхождение справочное', 'Small sample (n < 15) — informational only')
                                  : undefined
                              }
                            >
                              {fmtSigned(delta, 1)}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </section>
      </div>

      <Modal
        open={saveModalOpen}
        onClose={() => !saving && setSaveModalOpen(false)}
        title={tr('Сохранить скан клонов и связей', 'Save Clones & Links Scan')}
      >
        <form onSubmit={(e) => void handleConfirmSimilaritySave(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Название', 'Title')}</span>
            <input
              className="pd-input"
              data-testid="af-similarity-save-title-input"
              required
              autoFocus
              value={saveTitle}
              onChange={(e) => setSaveTitle(e.target.value)}
            />
          </label>
          <label className="pots-field-col">
            <span>{tr('Папка (через /)', 'Folder (use / for nested)')}</span>
            <input
              className="pd-input"
              list="af-similarity-folders"
              value={saveFolder}
              onChange={(e) => setSaveFolder(e.target.value)}
              placeholder={tr('Корень (без папки)', 'Root (no folder)')}
            />
            <datalist id="af-similarity-folders">
              {runFolders.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={saving} onClick={() => setSaveModalOpen(false)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="submit"
              className="pd-btn gold"
              data-testid="af-similarity-save-confirm"
              disabled={saving || !saveTitle.trim()}
            >
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>
    </div>
  );
};
