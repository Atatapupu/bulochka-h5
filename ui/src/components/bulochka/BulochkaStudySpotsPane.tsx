import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Ban,
  BookOpen,
  Cloud,
  Compass,
  FolderPlus,
  MessageSquare,
  RefreshCw,
  Search,
  Trash2,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaStatusDto,
  BulochkaStudySetRecord,
  HandDetailResponse,
  StudySetDetailResponse,
  StudySetHandItemDto,
  SubjectSpec,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { fmtDateCompact, fmtInt, fmtSignedBb, formatPositionLabel } from '../../utils/format';
import { formatBadgeShort } from '../../utils/handText';
import { CardRow } from '../CardTile';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import { VisualTableReplayer } from '../hand/VisualTableReplayer';
import { ResearchFolderTree } from '../research/ResearchFolderTree';
import {
  BulochkaHandPanel,
  buildHeroDecisionStepMap,
  bulochkaActionLabel,
  bulochkaConsensusDisplay,
  bulochkaStreetLabel,
  findDecisionForCard,
  resolveEvalSeat,
  zoneCssClass,
} from './BulochkaHandPanel';

const SINGLE_EVALS_ID = '__single_evals__';

const itemKey = (it: StudySetHandItemDto): string => it.eval_key || `${it.ord}:${it.hand_uid}`;

const ACTION_COLOR_VAR: Record<string, string> = {
  fold: 'var(--a-fold, #6f7785)',
  check: 'var(--a-check, #5ba4cf)',
  call: 'var(--a-call, #46b978)',
  raise: 'var(--a-raise, #e8b873)',
  allin: 'var(--a-allin, #e05252)',
};

function isStudyActiveStatus(status?: string | null): boolean {
  const s = (status || '').trim().toLowerCase();
  return s === 'running' || s === 'queued' || s === 'processing' || s === 'uploading';
}

function normalizeConsensusAction(raw?: string | null): 'fold' | 'check' | 'call' | 'raise' | 'allin' | '' {
  const s = (raw || '').trim().toLowerCase();
  if (!s) return '';
  if (s.includes('allin') || s.includes('all-in') || s.includes('all_in')) return 'allin';
  if (s.includes('raise') || s.includes('bet')) return 'raise';
  if (s.includes('call')) return 'call';
  if (s.includes('check')) return 'check';
  if (s.includes('fold')) return 'fold';
  return '';
}

function zonePillClass(zone: string): string {
  if (zone === 'ok') return 'zone-ok';
  return zoneCssClass(zone);
}

function isCleanMistakesHand(
  item: StudySetHandItemDto,
  set?: BulochkaStudySetRecord | null
): boolean {
  return (
    !item.eval &&
    set?.mode === 'mistakes' &&
    (item.status === 'done' || item.status === 'cached' || set?.status === 'done')
  );
}

interface BulochkaStudySpotsPaneProps {
  dbKey: string;
  dbIdentity?: string;
  subject: SubjectSpec;
  bulochkaStatus: BulochkaStatusDto | null;
  pendingStudySetId?: string | null;
  onConsumedPendingStudySet?: () => void;
  refreshRev?: number;
  onBulochkaChanged: () => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const BulochkaStudySpotsPane: React.FC<BulochkaStudySpotsPaneProps> = ({
  dbKey,
  dbIdentity,
  subject,
  bulochkaStatus,
  pendingStudySetId,
  onConsumedPendingStudySet,
  refreshRev = 0,
  onBulochkaChanged,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:/\\]*$/, '') : '');
  const [sets, setSets] = useState<BulochkaStudySetRecord[]>([]);
  const [folders, setFolders] = useState<string[]>([]);
  const [loadingSets, setLoadingSets] = useState(false);
  const [syncingCloud, setSyncingCloud] = useState(false);
  const [selectedSetId, setSelectedSetId] = useState<string>(SINGLE_EVALS_ID);
  const [detail, setDetail] = useState<StudySetDetailResponse | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [confirmDeleteSetOpen, setConfirmDeleteSetOpen] = useState(false);
  const [folderModal, setFolderModal] = useState<
    | null
    | { mode: 'create'; parentPath: string; value: string }
    | { mode: 'rename'; oldPath: string; value: string }
  >(null);
  const [confirmDeleteFolder, setConfirmDeleteFolder] = useState<string | null>(null);
  const [studySetSearch, setStudySetSearch] = useState<string>('');

  // Local instant filters inside active study set
  const [zoneFilter, setZoneFilter] = useState<'all' | 'ok' | '10-20%' | '<10%'>('all');
  const [streetFilter, setStreetFilter] = useState<string>('');
  const [consensusFilter, setConsensusFilter] = useState<string>('');
  const [heroFilter, setHeroFilter] = useState<string>('');
  const [topicFilter, setTopicFilter] = useState<string>('');

  // Embedded replayer + BulochkaHandPanel
  const [selectedHandKey, setSelectedHandKey] = useState<string | null>(null);
  const [selectedHand, setSelectedHand] = useState<HandDetailResponse | null>(null);
  const [loadingHand, setLoadingHand] = useState(false);
  const [stepIdx, setStepIdx] = useState(0);
  const [unitMode, setUnitMode] = useState<'bb' | 'cash'>('bb');
  const [maskNames, setMaskNames] = useState(false);

  const pollRef = useRef<number | null>(null);
  const heroPid = subject.kind === 'player' ? subject.player_id : null;
  const aliasId = subject.kind === 'alias' ? subject.alias_id : null;

  const loadSets = useCallback(
    async (signal?: AbortSignal) => {
      setLoadingSets(true);
      try {
        const [res, fRes] = await Promise.all([
          api.bulochkaStudySets(signal),
          api.bulochkaStudyFolders().catch(() => ({ folders: [] as string[] })),
        ]);
        if (signal?.aborted) return;
        setSets(res.sets);
        const mergedFolders = new Set<string>([...(res.folders ?? []), ...(fRes.folders ?? [])]);
        for (const s of res.sets) {
          if (s.folder && s.folder.trim()) mergedFolders.add(s.folder.trim());
        }
        setFolders(Array.from(mergedFolders).sort((a, b) => a.localeCompare(b)));
        if (pendingStudySetId) {
          setSelectedSetId(pendingStudySetId);
          onConsumedPendingStudySet?.();
        } else if (
          selectedSetId !== SINGLE_EVALS_ID &&
          !res.sets.some((s) => s.set_id === selectedSetId)
        ) {
          setSelectedSetId(res.sets[0]?.set_id ?? SINGLE_EVALS_ID);
        } else if (selectedSetId === SINGLE_EVALS_ID && res.sets.length > 0 && !detail) {
          setSelectedSetId(res.sets[0].set_id);
        }
      } catch {
        if (!signal?.aborted) setSets([]);
      } finally {
        if (!signal?.aborted) setLoadingSets(false);
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [stableDb, refreshRev]
  );

  useEffect(() => {
    if (pendingStudySetId) {
      setSelectedSetId(pendingStudySetId);
      setZoneFilter('all');
      setStreetFilter('');
      setConsensusFilter('');
      setHeroFilter('');
      setTopicFilter('');
      onConsumedPendingStudySet?.();
      void loadSets();
    }
  }, [pendingStudySetId, onConsumedPendingStudySet, loadSets]);

  useEffect(() => {
    const ac = new AbortController();
    void loadSets(ac.signal);
    return () => ac.abort();
  }, [loadSets]);

  const detailSeqRef = useRef(0);

  const loadDetail = useCallback(
    async (setId: string, signal?: AbortSignal, silent = false) => {
      if (!setId) return;
      const seq = ++detailSeqRef.current;
      if (!silent) setLoadingDetail(true);
      try {
        const res = await api.bulochkaStudySetDetail(setId, undefined, signal);
        if (signal?.aborted || detailSeqRef.current !== seq) return;
        setDetail(res);
        setSets((prev) => {
          if (setId === SINGLE_EVALS_ID) return prev;
          const idx = prev.findIndex((s) => s.set_id === res.set.set_id);
          if (idx === -1) return [res.set, ...prev];
          const copy = [...prev];
          copy[idx] = res.set;
          return copy;
        });
      } catch {
        if (!signal?.aborted && !silent && detailSeqRef.current === seq) setDetail(null);
      } finally {
        if (!signal?.aborted && !silent && detailSeqRef.current === seq) setLoadingDetail(false);
      }
    },
    []
  );

  useEffect(() => {
    setZoneFilter('all');
    setStreetFilter('');
    setConsensusFilter('');
    setHeroFilter('');
    setTopicFilter('');
    setSelectedHandKey(null);
    setSelectedHand(null);
    const ac = new AbortController();
    void loadDetail(selectedSetId, ac.signal, false);
    return () => ac.abort();
  }, [selectedSetId, loadDetail]);

  const detailActive = isStudyActiveStatus(detail?.set.status);

  // Live 1.5s progress polling while study set evaluates or upload runs
  useEffect(() => {
    if (!detailActive || !selectedSetId || selectedSetId === SINGLE_EVALS_ID) return;
    let cancelled = false;
    let tickAc: AbortController | null = null;
    const tick = async () => {
      tickAc?.abort();
      const ac = new AbortController();
      tickAc = ac;
      await loadDetail(selectedSetId, ac.signal, true);
      if (cancelled || ac.signal.aborted) return;
      pollRef.current = window.setTimeout(() => void tick(), 1500);
    };
    pollRef.current = window.setTimeout(() => void tick(), 1500);
    return () => {
      cancelled = true;
      tickAc?.abort();
      if (pollRef.current != null) window.clearTimeout(pollRef.current);
    };
  }, [detailActive, selectedSetId, loadDetail]);

  // Trigger parent Bulochka account refresh once a running set completes
  const prevStatusRef = useRef<string | undefined>(undefined);
  useEffect(() => {
    const cur = detail?.set.status;
    if (
      prevStatusRef.current &&
      isStudyActiveStatus(prevStatusRef.current) &&
      cur &&
      !isStudyActiveStatus(cur)
    ) {
      onBulochkaChanged();
    }
    prevStatusRef.current = cur;
  }, [detail?.set.status, onBulochkaChanged]);

  const items = detail?.items ?? [];

  const distinctHeroes = useMemo(() => {
    const s = new Set<string>();
    for (const it of items) {
      const h = (it.hero_name || '').trim();
      if (h) s.add(h);
    }
    return Array.from(s).sort((a, b) => a.localeCompare(b));
  }, [items]);

  const distinctTopics = useMemo(() => {
    const s = new Set<string>();
    for (const it of items) {
      const t = (it.primary_topic || '').trim();
      if (t) s.add(t);
    }
    return Array.from(s).sort((a, b) => a.localeCompare(b));
  }, [items]);

  const filteredItems = useMemo(() => {
    return items.filter((item) => {
      if (zoneFilter !== 'all') {
        if (zoneFilter === 'ok') {
          const evalOk = Boolean(item.eval) && (item.worst_zone || 'ok') === 'ok';
          if (!evalOk && !isCleanMistakesHand(item, detail?.set)) return false;
        } else {
          if (!item.eval) return false;
          const z = item.worst_zone || 'ok';
          if (zoneFilter === '10-20%' && z !== '10-20%') return false;
          if (zoneFilter === '<10%' && z !== '<10%') return false;
        }
      }
      if (streetFilter) {
        const focusMatch = detail?.set.focus_street
          ? item.focus_street_matched &&
            detail.set.focus_street.toLowerCase() === streetFilter
          : false;
        const anyStreetDec = item.eval?.decisions.some(
          (d) => (d.street || '').toLowerCase() === streetFilter
        );
        if (!focusMatch && !anyStreetDec && item.primary_street !== streetFilter) {
          return false;
        }
      }
      if (consensusFilter) {
        const norm = normalizeConsensusAction(item.focus_models_consensus);
        if (norm !== consensusFilter) return false;
      }
      if (heroFilter && (item.hero_name || '').trim() !== heroFilter) {
        return false;
      }
      if (topicFilter && (item.primary_topic || '').trim() !== topicFilter) {
        return false;
      }
      return true;
    });
  }, [items, zoneFilter, streetFilter, consensusFilter, heroFilter, topicFilter, detail?.set.focus_street]);

  const selectedItem: StudySetHandItemDto | null = useMemo(
    () =>
      filteredItems.find((i) => itemKey(i) === selectedHandKey) ??
      filteredItems[0] ??
      null,
    [filteredItems, selectedHandKey]
  );
  const selectedKey = selectedItem ? itemKey(selectedItem) : null;

  // Load HandDetail + auto-jump replayer to exact focus street decision index!
  useEffect(() => {
    if (!selectedItem) {
      setSelectedHand(null);
      return;
    }
    const ac = new AbortController();
    setLoadingHand(true);
    const req = selectedItem.eval_key
      ? api.bulochkaStudyHand(selectedItem.eval_key, ac.signal)
      : api.getHand(selectedItem.hand_uid, selectedItem.hero_player_id || heroPid, ac.signal, aliasId);
    req
      .then((h) => {
        if (ac.signal.aborted) return;
        setSelectedHand(h);
        const stepMap = buildHeroDecisionStepMap(
          h,
          resolveEvalSeat(h, selectedItem.eval?.hero ?? selectedItem.hero_name, null)
        );
        const decIdx = selectedItem.focus_dec_index ?? 0;
        const targetIdx =
          decIdx < stepMap.length ? stepMap[decIdx] : Math.max(0, h.steps.length - 1);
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
    selectedKey,
    selectedItem?.eval_key,
    selectedItem?.hand_uid,
    selectedItem?.hero_player_id,
    selectedItem?.hero_name,
    selectedItem?.eval?.hero,
    selectedItem?.focus_dec_index,
    heroPid,
    aliasId,
  ]);

  const handleCancelSet = async () => {
    if (!detail || cancelling || detail.set.set_id === SINGLE_EVALS_ID) return;
    setCancelling(true);
    try {
      await api.bulochkaStudySetCancel(detail.set.set_id);
      await loadDetail(detail.set.set_id, undefined, true);
      onNotify('info', tr('Оценка спота остановлена.', 'Spot evaluation cancelled.'));
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось остановить набор', 'Cancel failed')
      );
    } finally {
      setCancelling(false);
    }
  };

  const handleDeleteSet = async () => {
    if (!detail || deleting || detail.set.set_id === SINGLE_EVALS_ID) return;
    setDeleting(true);
    try {
      const targetId = detail.set.set_id;
      await api.bulochkaStudySetDelete(targetId);
      setConfirmDeleteSetOpen(false);
      setSets((prev) => prev.filter((s) => s.set_id !== targetId));
      const remaining = sets.filter((s) => s.set_id !== targetId);
      setSelectedSetId(remaining[0]?.set_id ?? SINGLE_EVALS_ID);
      onNotify(
        'info',
        tr(
          'Набор удалён (локальный кэш разборов сохранён).',
          'Study set deleted (local evaluation cache preserved).'
        )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка удаления набора', 'Delete failed')
      );
    } finally {
      setDeleting(false);
    }
  };

  const handleMoveSetFolder = async (setId: string, targetFolder: string) => {
    try {
      const res = await api.bulochkaMoveStudySetFolder(setId, targetFolder);
      setSets((prev) =>
        prev.map((s) => (s.set_id === setId ? { ...s, folder: res.folder } : s))
      );
      if (detail?.set.set_id === setId) {
        setDetail((prev) =>
          prev ? { ...prev, set: { ...prev.set, folder: res.folder } } : prev
        );
      }
      const merged = new Set<string>(res.folders ?? []);
      if (res.folder) merged.add(res.folder);
      setFolders(Array.from(merged).sort((a, b) => a.localeCompare(b)));
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось переместить спот-набор в папку', 'Failed to move study set to folder')
      );
    }
  };

  const handleSyncCloud = async () => {
    if (syncingCloud) return;
    setSyncingCloud(true);
    try {
      const res = await api.bulochkaSyncStudySetsCloud(false);
      await loadSets();
      if (selectedSetId) {
        void loadDetail(selectedSetId, undefined, true);
      }
      onBulochkaChanged();
      const parts: string[] = [];
      if (res.evals_synced > 0) {
        parts.push(tr(`разборов: ${fmtInt(res.evals_synced)}`, `evals: ${fmtInt(res.evals_synced)}`));
      }
      if (res.study_sets_pulled > 0) {
        parts.push(tr(`загружено: ${fmtInt(res.study_sets_pulled)}`, `pulled: ${fmtInt(res.study_sets_pulled)}`));
      }
      if (res.study_sets_pushed > 0) {
        parts.push(tr(`отправлено: ${fmtInt(res.study_sets_pushed)}`, `pushed: ${fmtInt(res.study_sets_pushed)}`));
      }
      if (res.study_sets_deleted > 0) {
        parts.push(tr(`удалено: ${fmtInt(res.study_sets_deleted)}`, `deleted: ${fmtInt(res.study_sets_deleted)}`));
      }
      onNotify(
        'good',
        parts.length > 0
          ? `${tr('Облачная синхронизация спотов:', 'Cloud spot sync:')} ${parts.join(' · ')}`
          : tr('Споты синхронизированы с облаком.', 'Study spots are in sync with cloud.')
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось синхронизировать споты с облаком', 'Cloud spot sync failed')
      );
    } finally {
      setSyncingCloud(false);
    }
  };

  const handleSubmitFolderModal = async () => {
    if (!folderModal) return;
    const raw = folderModal.value.trim().replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    if (!raw) return;
    try {
      if (folderModal.mode === 'create') {
        const fullPath = folderModal.parentPath ? `${folderModal.parentPath}/${raw}` : raw;
        const res = await api.bulochkaCreateStudyFolder(fullPath);
        setFolders(res.folders);
        onNotify('good', tr(`Папка «${fullPath}» создана`, `Folder "${fullPath}" created`));
      } else {
        const oldPath = folderModal.oldPath;
        const parts = oldPath.split('/');
        parts[parts.length - 1] = raw;
        const newPath = parts.join('/');
        if (newPath !== oldPath) {
          const res = await api.bulochkaRenameStudyFolder(oldPath, newPath);
          setFolders(res.folders);
          await loadSets();
          if (detail && detail.set.set_id !== SINGLE_EVALS_ID) {
            void loadDetail(detail.set.set_id, undefined, true);
          }
          onNotify('good', tr(`Папка переименована в «${newPath}»`, `Folder renamed to "${newPath}"`));
        }
      }
      setFolderModal(null);
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка операции с папкой', 'Folder operation failed')
      );
    }
  };

  const handleConfirmDeleteFolder = async () => {
    if (!confirmDeleteFolder) return;
    const target = confirmDeleteFolder;
    try {
      const res = await api.bulochkaDeleteStudyFolder(target);
      setFolders(res.folders);
      setConfirmDeleteFolder(null);
      await loadSets();
      if (detail && detail.set.set_id !== SINGLE_EVALS_ID) {
        void loadDetail(detail.set.set_id, undefined, true);
      }
      onNotify('info', tr(`Папка «${target}» удалена`, `Folder "${target}" deleted`));
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось удалить папку', 'Failed to delete folder')
      );
    }
  };

  const studyTreeItems = useMemo(() => {
    const q = studySetSearch.trim().toLowerCase();
    return sets
      .filter((s) => !q || s.name.toLowerCase().includes(q) || (s.folder ?? '').toLowerCase().includes(q))
      .map((s) => ({
        ...s,
        id: s.set_id,
        folder: s.folder ?? '',
      }));
  }, [sets, studySetSearch]);

  const folderSelectOptions = useMemo(
    () => [
      { value: '', label: tr('Без папки (корень)', 'Root folder') },
      ...folders.map((f) => ({ value: f, label: f })),
    ],
    [folders, tr]
  );

  const handleMarkMetaOptimistic = useCallback(
    (
      handUid: number,
      patch: { reviewed?: boolean; starred?: boolean },
      _cabinetHandId?: string | null,
      studyEvalKey?: string | null
    ) => {
      setDetail((prev) => {
        if (!prev) return prev;
        return {
          ...prev,
          items: prev.items.map((it) =>
            (studyEvalKey ? it.eval_key === studyEvalKey : it.hand_uid === handUid)
              ? {
                  ...it,
                  reviewed: patch.reviewed ?? it.reviewed,
                  starred: patch.starred ?? it.starred,
                }
              : it
          ),
        };
      });
    },
    []
  );

  const summary = detail?.summary ?? null;
  const curSet = detail?.set ?? null;
  const pctDone =
    curSet && curSet.total_hands > 0
      ? Math.min(100, Math.round((curSet.done_hands / curSet.total_hands) * 100))
      : 0;

  return (
    <div className="bul-study-layout">
      {/* Left Sidebar: Pinned Single Evals + Folder Tree of Saved Spot Sets */}
      <aside className="bul-study-sidebar pd-panel" aria-label={tr('Наборы разбора спотов', 'Spot study sets')}>
        <div className="bul-study-side-head">
          <span>{tr('Сохранённые споты', 'Saved Spots')}</span>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              onClick={() => setFolderModal({ mode: 'create', parentPath: '', value: '' })}
              title={tr('Создать папку для спотов', 'Create study folder')}
              aria-label={tr('Создать папку', 'Create folder')}
            >
              <FolderPlus size={12} />
            </button>
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              disabled={syncingCloud || !bulochkaStatus?.connected}
              onClick={() => void handleSyncCloud()}
              title={tr('Облачная синхронизация спотов и разборов с bulochka.gg', 'Cloud sync study spots & evals with bulochka.gg')}
              aria-label={tr('Облачная синхронизация спотов', 'Cloud sync study spots')}
            >
              <Cloud size={12} className={syncingCloud ? 'spin' : undefined} />
            </button>
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              disabled={loadingSets}
              onClick={() => void loadSets()}
              title={tr('Обновить список наборов', 'Refresh study sets')}
              aria-label={tr('Обновить список наборов', 'Refresh study sets')}
            >
              <RefreshCw size={12} className={loadingSets ? 'spin' : undefined} />
            </button>
          </div>
        </div>
        <div className="bul-study-side-scroll">
          {sets.length > 3 || studySetSearch.trim() ? (
            <div style={{ position: 'relative', display: 'flex', alignItems: 'center', marginBottom: 6 }}>
              <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
              <input
                className="pd-input xs"
                data-testid="study-sets-search"
                style={{ width: '100%', paddingLeft: 24, height: 26 }}
                value={studySetSearch}
                onChange={(e) => setStudySetSearch(e.target.value)}
                placeholder={tr('Поиск наборов…', 'Search sets…')}
              />
            </div>
          ) : null}
          <button
            type="button"
            className={`bul-study-set-item ${selectedSetId === SINGLE_EVALS_ID ? 'active' : ''}`}
            style={{ marginBottom: 4, borderColor: selectedSetId === SINGLE_EVALS_ID ? undefined : 'var(--accent-border)' }}
            onClick={() => setSelectedSetId(SINGLE_EVALS_ID)}
          >
            <div className="bul-study-set-top">
              <span className="bul-study-set-name">
                <BookOpen size={12} style={{ verticalAlign: -2, marginRight: 5, color: 'var(--accent)' }} />
                {tr('Одиночные разборы', 'Single Evaluations')}
              </span>
            </div>
            <div className="bul-study-set-meta">
              <span className="faint">
                {tr('Все /evaluate (закреплено)', 'All /evaluate (pinned)')}
              </span>
            </div>
          </button>

          <ResearchFolderTree
            scope="study-sets"
            folders={folders}
            items={studyTreeItems}
            emptyText={tr('Сохранённых спот-наборов пока нет.', 'No saved spot sets yet.')}
            onCreateSubfolder={(parent) => setFolderModal({ mode: 'create', parentPath: parent, value: '' })}
            onRenameFolder={(fullPath) =>
              setFolderModal({
                mode: 'rename',
                oldPath: fullPath,
                value: fullPath.split('/').pop() ?? fullPath,
              })
            }
            onDeleteFolder={(fullPath) => setConfirmDeleteFolder(fullPath)}
            onDropItemToFolder={(setId, targetFolder) => void handleMoveSetFolder(setId, targetFolder)}
            renderItem={(s) => {
              const active = selectedSetId === s.set_id;
              const isRun = isStudyActiveStatus(s.status);
              return (
                <button
                  key={s.set_id}
                  type="button"
                  className={`bul-study-set-item ${active ? 'active' : ''}`}
                  onClick={() => setSelectedSetId(s.set_id)}
                >
                  <div className="bul-study-set-top">
                    <span className="bul-study-set-name" title={s.name}>
                      {s.name}
                    </span>
                    {isRun ? <span className="pop-eval-dot" /> : null}
                  </div>
                  <div className="bul-study-set-meta">
                    <span className="pd-badge" style={{ fontSize: 10 }}>
                      {s.mode === 'study_all' ? tr('Все ходы', 'All actions') : tr('Ошибки', 'Mistakes')}
                    </span>
                    <span className="num faint">
                      {fmtInt(s.done_hands)}/{fmtInt(s.total_hands)}
                    </span>
                    <span className="faint">{fmtDateCompact(s.created_at)}</span>
                  </div>
                </button>
              );
            }}
          />
        </div>
      </aside>

      {/* Main Content: Summary Header + Filters + Hand List + Replayer/Panel */}
      <div className="bul-study-main">
        {curSet ? (
          <div className="bul-study-summary pd-panel">
            <div className="bul-study-sum-head">
              <div style={{ minWidth: 0, display: 'grid', gap: 2 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  <b style={{ fontSize: 13.5 }}>{curSet.name}</b>
                  <span className="pd-badge gold" style={{ fontSize: 10 }}>
                    {curSet.mode === 'study_all' ? tr('Все ходы моделей', 'All Model Actions') : tr('Ошибки <20%', 'Mistakes <20%')}
                  </span>
                  {curSet.focus_street ? (
                    <span className="pd-badge" style={{ fontSize: 10 }}>
                      <Compass size={10} style={{ marginRight: 3 }} />
                      {bulochkaStreetLabel(curSet.focus_street, lang)}
                    </span>
                  ) : null}
                  {curSet.status === 'cancelled' ? (
                    <span className="pd-badge" style={{ fontSize: 10, color: 'var(--warn)' }}>
                      {tr('Остановлен', 'Cancelled')}
                    </span>
                  ) : curSet.status === 'error' ? (
                    <span className="pd-badge" style={{ fontSize: 10, color: 'var(--a-allin)' }}>
                      {tr('Ошибка', 'Error')}
                    </span>
                  ) : isStudyActiveStatus(curSet.status) ? (
                    <span className="pd-badge" style={{ fontSize: 10, color: 'var(--accent)' }}>
                      {fmtInt(curSet.done_hands)}/{fmtInt(curSet.total_hands)} ({pctDone}%)
                    </span>
                  ) : null}
                </div>
                <div className="faint" style={{ fontSize: 11.5 }}>
                  {curSet.subject_label}
                  {summary ? (
                    <>
                      {' · '}
                      {tr('разобрано', 'evaluated')}: <b>{fmtInt(summary.evaluated_hands)}</b>
                      {summary.ok_hands > 0 ? <> · OK: <b style={{ color: 'var(--hero)' }}>{fmtInt(summary.ok_hands)}</b></> : null}
                      {summary.zone_10_20_hands > 0 ? <> · 10–20%: <b style={{ color: 'var(--warn)' }}>{fmtInt(summary.zone_10_20_hands)}</b></> : null}
                      {summary.zone_lt10_hands > 0 ? <> · &lt;10%: <b style={{ color: 'var(--a-allin)' }}>{fmtInt(summary.zone_lt10_hands)}</b></> : null}
                      {summary.pending_hands > 0 ? <> · {tr('ждёт', 'pending')}: {fmtInt(summary.pending_hands)}</> : null}
                      {summary.failed_hands > 0 ? <> · {tr('ошибок расчёта', 'failed')}: {fmtInt(summary.failed_hands)}</> : null}
                    </>
                  ) : null}
                  {curSet.error_text ? ` · ${curSet.error_text}` : ''}
                </div>
              </div>

              {curSet.set_id !== SINGLE_EVALS_ID ? (
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flex: 'none', flexWrap: 'wrap' }}>
                  <PdSelect
                    size="xs"
                    ariaLabel={tr('Папка спот-набора', 'Spot set folder')}
                    style={{ minWidth: 145, maxWidth: 210 }}
                    value={curSet.folder ?? ''}
                    options={folderSelectOptions}
                    onChange={(nextFolder) => void handleMoveSetFolder(curSet.set_id, nextFolder)}
                  />
                  {isStudyActiveStatus(curSet.status) ? (
                    <button
                      type="button"
                      className="pd-btn xs"
                      disabled={cancelling}
                      onClick={() => void handleCancelSet()}
                    >
                      <Ban size={12} />
                      {cancelling ? tr('Стоп…', 'Stopping…') : tr('Остановить', 'Stop')}
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="pd-btn xs ghost-danger"
                    disabled={deleting}
                    onClick={() => setConfirmDeleteSetOpen(true)}
                    title={tr('Удалить этот набор (оценённые руки останутся в кэше)', 'Delete study set (keeps cached evals)')}
                  >
                    <Trash2 size={12} />
                    {tr('Удалить', 'Delete')}
                  </button>
                </div>
              ) : null}
            </div>

            {isStudyActiveStatus(curSet.status) && curSet.total_hands > 0 ? (
              <div className="bul-progress-track">
                <div className="bul-progress-fill" style={{ width: `${pctDone}%` }} />
              </div>
            ) : null}

            {/* Arithmetic-Mean Model Action Frequencies (STRICTLY arithmetic means + explicit sample size n, zero medians!) */}
            {summary && summary.decision_samples > 0 ? (
              <div className="bul-study-freq-box">
                <div className="bul-study-freq-meta">
                  <span>
                    <b>{tr('Средние частоты моделей', 'Arithmetic Mean Model Frequencies')}</b>
                    {summary.focus_street && summary.target_street_decisions > 0 ? (
                      <> · {bulochkaStreetLabel(summary.focus_street, lang)}</>
                    ) : summary.focus_street && summary.target_street_decisions === 0 ? (
                      <> · {tr('все улицы (нет решений на целевой)', 'all streets (no target street decs)')}</>
                    ) : (
                      <> · {tr('все улицы', 'all streets')}</>
                    )}
                    {' · '}
                    <span className="num">n = {fmtInt(summary.decision_samples)}</span> {tr('решений', 'decisions')}
                  </span>
                  {summary.avg_raise_size_pot_pct != null && summary.raise_size_samples > 0 ? (
                    <span className="num dim">
                      {tr('Средний сайз бет/рейза:', 'Mean bet/raise:')}{' '}
                      <b style={{ color: 'var(--accent)' }}>{summary.avg_raise_size_pot_pct.toFixed(1)}%</b>{' '}
                      (n = {fmtInt(summary.raise_size_samples)})
                    </span>
                  ) : null}
                </div>

                <div className="bul-study-freq-bar" aria-label={tr('Распределение действий моделей', 'Model action frequencies')}>
                  {summary.action_frequencies
                    .filter((af) => af.mean_pct >= 0.5)
                    .map((af) => (
                      <div
                        key={af.action}
                        style={{
                          width: `${Math.max(0, af.mean_pct)}%`,
                          background: ACTION_COLOR_VAR[af.action] || 'var(--accent)',
                        }}
                        title={`${bulochkaActionLabel(af.action, lang)}: ${af.mean_pct.toFixed(1)}%`}
                      />
                    ))}
                </div>

                <div className="bul-study-pills">
                  {summary.action_frequencies.map((af) => (
                    <span key={af.action} className="bul-study-freq-chip num">
                      <i
                        className="bul-legend-swatch"
                        style={{ background: ACTION_COLOR_VAR[af.action] || 'var(--accent)' }}
                      />
                      <span>{bulochkaActionLabel(af.action, lang)}</span>
                      <b>{af.mean_pct.toFixed(1)}%</b>
                    </span>
                  ))}
                </div>
              </div>
            ) : null}

            {/* Study Filters: Zone + Street + Model Consensus Action */}
            <div className="bul-study-filters">
              <div className="pd-seg sm" role="group" aria-label={tr('Зона решения', 'Decision zone')}>
                {(
                  [
                    { id: 'all', label: `${tr('Все', 'All')} (${fmtInt(items.length)})` },
                    { id: 'ok', label: `OK (${fmtInt(summary?.ok_hands ?? 0)})` },
                    { id: '10-20%', label: `10–20% (${fmtInt(summary?.zone_10_20_hands ?? 0)})` },
                    { id: '<10%', label: `<10% (${fmtInt(summary?.zone_lt10_hands ?? 0)})` },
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

              <PdSelect
                size="sm"
                ariaLabel={tr('Фильтр по улице', 'Street filter')}
                value={streetFilter}
                style={{ minWidth: 112, flex: '0 1 140px' }}
                options={[
                  { value: '', label: tr('Все улицы', 'All streets') },
                  { value: 'preflop', label: tr('Префлоп', 'Preflop') },
                  { value: 'flop', label: tr('Флоп', 'Flop') },
                  { value: 'turn', label: tr('Тёрн', 'Turn') },
                  { value: 'river', label: tr('Ривер', 'River') },
                ]}
                onChange={(v) => setStreetFilter(v)}
              />

              <div className="pd-seg sm bul-study-consensus-seg" role="group" aria-label={tr('Консенсус моделей', 'Model consensus action')}>
                {(
                  [
                    { id: '', label: tr('Любой ход моделей', 'Any model move') },
                    { id: 'fold', label: bulochkaActionLabel('fold', lang) },
                    { id: 'check', label: bulochkaActionLabel('check', lang) },
                    { id: 'call', label: bulochkaActionLabel('call', lang) },
                    { id: 'raise', label: bulochkaActionLabel('raise', lang) },
                    { id: 'allin', label: bulochkaActionLabel('allin', lang) },
                  ] as const
                ).map((cf) => (
                  <button
                    key={cf.id || 'any'}
                    type="button"
                    aria-pressed={consensusFilter === cf.id}
                    onClick={() => setConsensusFilter(cf.id)}
                  >
                    {cf.label}
                  </button>
                ))}
              </div>

              {distinctHeroes.length > 1 ? (
                <PdSelect
                  size="sm"
                  ariaLabel={tr('Фильтр по игроку', 'Player filter')}
                  value={heroFilter}
                  style={{ minWidth: 118, flex: '0 1 160px' }}
                  options={[
                    { value: '', label: tr('Все игроки', 'All players') },
                    ...distinctHeroes.map((h) => ({ value: h, label: h })),
                  ]}
                  onChange={(v) => setHeroFilter(v)}
                />
              ) : null}

              {distinctTopics.length > 0 ? (
                <PdSelect
                  size="sm"
                  ariaLabel={tr('Фильтр по теме', 'Topic filter')}
                  value={topicFilter}
                  style={{ minWidth: 118, flex: '0 1 160px' }}
                  options={[
                    { value: '', label: tr('Все темы', 'All topics') },
                    ...distinctTopics.map((t) => ({ value: t, label: t })),
                  ]}
                  onChange={(v) => setTopicFilter(v)}
                />
              ) : null}

              <span className="faint num" style={{ marginLeft: 'auto', fontSize: 11.5 }}>
                {tr('Показано:', 'Shown:')} <b>{fmtInt(filteredItems.length)}</b>
              </span>
            </div>
          </div>
        ) : null}

        {loadingDetail && items.length === 0 ? (
          <div className="pd-panel vy-empty-panel">
            <span className="dim">{tr('Загрузка разбора спота…', 'Loading spot study…')}</span>
          </div>
        ) : filteredItems.length === 0 ? (
          <div className="pd-panel vy-empty-panel">
            <span className="dim" style={{ textAlign: 'center', maxWidth: 440 }}>
              {selectedSetId === SINGLE_EVALS_ID && items.length === 0
                ? tr(
                    'Здесь появятся все наборы «Изучение спота» из попапов/отчётов и разовые /evaluate-разборы. Откройте любой стат в Попапах → Вычитка.',
                    'Spot Study sets from Popups/Reports and single-hand /evaluate reviews appear here. Open any stat in Popups → Vychitka.'
                  )
                : tr('Нет раздач под выбранные фильтры.', 'No hands match active filters.')}
            </span>
          </div>
        ) : (
          <div className="vy-workspace">
            <aside className="vy-list-pane" aria-label={tr('Раздачи спота', 'Spot study hands')}>
              <div className="vy-list-scroll">
                {filteredItems.map((it) => {
                  const keyStr = itemKey(it);
                  const active = selectedKey === keyStr;
                  const zone = it.eval ? it.worst_zone || 'ok' : it.status;
                  const cleanDone = isCleanMistakesHand(it, curSet);
                  return (
                    <button
                      key={keyStr}
                      type="button"
                      className={`vy-mistake-row ${active ? 'active' : ''} ${it.reviewed ? 'reviewed' : ''}`}
                      onClick={() => setSelectedHandKey(keyStr)}
                    >
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5, minWidth: 0, flexWrap: 'wrap' }}>
                          <CardRow cards={it.hole_cards} width={20} flat tight emptyPlaceholder />
                          <span className="pd-badge" style={{ fontSize: 10 }}>{formatPositionLabel(it.position) || '—'}</span>
                          {distinctHeroes.length > 1 && it.hero_name ? (
                            <span className="pd-badge" style={{ fontSize: 10 }}>{it.hero_name}</span>
                          ) : null}
                          {it.primary_topic ? (
                            <span className="pd-badge" style={{ fontSize: 10 }}>{it.primary_topic}</span>
                          ) : null}
                        </div>
                        {it.eval ? (
                          <span className={`bul-zone-pill ${zonePillClass(zone)}`}>
                            {zone === 'ok' ? 'OK' : zone}
                          </span>
                        ) : cleanDone ? (
                          <span
                            className="bul-zone-pill zone-ok"
                            title={tr('Вычитка завершена: ошибок <20% не найдено', 'Vychitka complete: no <20% mistakes found')}
                          >
                            OK
                          </span>
                        ) : (
                          <span className="pd-badge" style={{ fontSize: 10 }}>
                            {it.status === 'error'
                              ? tr('ошибка', 'err')
                              : curSet?.status === 'cancelled'
                                ? tr('остановлен', 'stopped')
                                : tr('ждёт', 'pending')}
                          </span>
                        )}
                      </div>

                      {it.eval ? (
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, fontSize: 11.5 }}>
                          <span>
                            <span className="faint">
                              {bulochkaStreetLabel(
                                (it.focus_street_matched && curSet?.focus_street) || it.primary_street,
                                lang
                              )}:
                            </span>{' '}
                            <b>{bulochkaActionLabel(it.focus_hero_action, lang)}</b>
                            <span className="faint"> → </span>
                            <b style={{ color: 'var(--accent)' }}>
                              {
                                bulochkaConsensusDisplay(
                                  findDecisionForCard(
                                    it.eval,
                                    it.focus_dec_index,
                                    (it.focus_street_matched && curSet?.focus_street) || it.primary_street
                                  ),
                                  it.focus_models_consensus,
                                  lang
                                ).label
                              }
                            </b>
                          </span>
                          <span
                            className="num"
                            style={{
                              fontWeight: 650,
                              color: it.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)',
                            }}
                          >
                            {fmtSignedBb(it.net_bb, 1)}
                          </span>
                        </div>
                      ) : cleanDone ? (
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, fontSize: 11.5 }}>
                          <span className="faint">{tr('Без ошибок <20%', 'No mistakes <20%')}</span>
                          <span
                            className="num"
                            style={{
                              fontWeight: 650,
                              color: it.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)',
                            }}
                          >
                            {fmtSignedBb(it.net_bb, 1)}
                          </span>
                        </div>
                      ) : it.error_text ? (
                        <div className="faint" style={{ fontSize: 11 }}>{it.error_text}</div>
                      ) : null}

                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                        {it.board_cards.length > 0 ? (
                          <CardRow cards={it.board_cards.slice(0, 5)} width={16} flat tight />
                        ) : (
                          <span className="faint" style={{ fontSize: 10.5 }}>{tr('Префлоп', 'Preflop')}</span>
                        )}
                        <span className="faint" style={{ fontSize: 10.5, display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                          <span className="num">{fmtDateCompact(it.timestamp_utc)}</span>
                          {(it.format === 'cash' || it.format === 'cash_hu') ? (
                            <span className="vy-fmt-tag" data-felt="cash">
                              {`${formatBadgeShort(it.format, lang)}${it.stakes ? ` ${it.stakes}` : ''}`}
                            </span>
                          ) : null}
                          {it.has_ask ? (
                            <span
                              className="bul-has-ask-pill"
                              title={tr('Есть ответ Булочки', 'Has Bulochka answer')}
                            >
                              <MessageSquare size={10} />
                            </span>
                          ) : null}
                          {it.starred ? <span style={{ color: 'var(--accent)' }}>★</span> : null}
                          {it.reviewed ? <span style={{ color: 'var(--hero)' }}>✓</span> : null}
                        </span>
                      </div>
                    </button>
                  );
                })}
              </div>
            </aside>

            <section className="vy-detail-pane">
              <div className="bul-replayer-pane">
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
                    {tr('Выберите раздачу слева', 'Select a hand on the left')}
                  </div>
                )}
              </div>

              {selectedHand ? (
                <BulochkaHandPanel
                  hand={selectedHand}
                  dbPath={stableDb || dbKey || null}
                  studyEvalKey={selectedItem?.eval_key ?? null}
                  targetPlayerId={selectedItem?.hero_player_id || heroPid}
                  aliasId={aliasId}
                  currentStepIdx={stepIdx}
                  onSelectStep={setStepIdx}
                  bulochkaStatus={bulochkaStatus}
                  onMarkMetaChanged={handleMarkMetaOptimistic}
                  onBulochkaChanged={onBulochkaChanged}
                  onNotify={onNotify}
                />
              ) : null}
            </section>
          </div>
        )}
      </div>

      {/* Create / Rename Folder Modal */}
      <Modal
        open={folderModal !== null}
        onClose={() => setFolderModal(null)}
        title={
          folderModal?.mode === 'rename'
            ? tr('Переименовать папку', 'Rename Folder')
            : tr('Новая папка для спотов', 'New Spot Folder')
        }
        footer={
          <>
            <button type="button" className="pd-btn" onClick={() => setFolderModal(null)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn gold"
              disabled={!folderModal?.value.trim()}
              onClick={() => void handleSubmitFolderModal()}
            >
              {folderModal?.mode === 'rename' ? tr('Сохранить', 'Save') : tr('Создать', 'Create')}
            </button>
          </>
        }
      >
        <div className="form-grid">
          {folderModal?.mode === 'create' && folderModal.parentPath ? (
            <div className="dim" style={{ fontSize: 12 }}>
              {tr('Внутри папки:', 'Inside folder:')} <b>{folderModal.parentPath}</b>
            </div>
          ) : null}
          <input
            className="pd-input"
            autoFocus
            value={folderModal?.value ?? ''}
            onChange={(e) =>
              setFolderModal((prev) => (prev ? { ...prev, value: e.target.value } : prev))
            }
            onKeyDown={(e) => {
              if (e.key === 'Enter' && folderModal?.value.trim()) {
                void handleSubmitFolderModal();
              }
            }}
            placeholder={tr('Например: 3Bet Pots / BTN', 'e.g. 3Bet Pots / BTN')}
          />
        </div>
      </Modal>

      {/* Delete Folder Modal */}
      <Modal
        open={confirmDeleteFolder !== null}
        onClose={() => setConfirmDeleteFolder(null)}
        title={tr('Удалить папку?', 'Delete Folder?')}
        footer={
          <>
            <button type="button" className="pd-btn" onClick={() => setConfirmDeleteFolder(null)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn danger"
              onClick={() => void handleConfirmDeleteFolder()}
            >
              {tr('Удалить папку', 'Delete Folder')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {tr(
            `Удалить папку «${confirmDeleteFolder ?? ''}»? Все спот-наборы внутри поднимутся в корень.`,
            `Delete folder "${confirmDeleteFolder ?? ''}"? Study sets inside will move up to root.`
          )}
        </p>
      </Modal>

      {/* Delete Study Set Modal */}
      <Modal
        open={confirmDeleteSetOpen}
        onClose={() => {
          if (!deleting) setConfirmDeleteSetOpen(false);
        }}
        title={tr('Удалить набор спотов?', 'Delete Study Set?')}
        footer={
          <>
            <button
              type="button"
              className="pd-btn"
              disabled={deleting}
              onClick={() => setConfirmDeleteSetOpen(false)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn danger"
              disabled={deleting}
              onClick={() => void handleDeleteSet()}
            >
              {deleting ? tr('Удаление…', 'Deleting…') : tr('Удалить', 'Delete')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {tr(
            `Удалить набор «${detail?.set.name ?? ''}»? Оценённые раздачи сохранятся в локальном кэше.`,
            `Delete set "${detail?.set.name ?? ''}"? Cached hand evaluations will remain preserved.`
          )}
        </p>
      </Modal>
    </div>
  );
};
