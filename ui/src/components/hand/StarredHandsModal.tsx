import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Copy,
  Download,
  Folder,
  FolderPlus,
  Pencil,
  Play,
  Search,
  Sparkles,
  Star,
  Trash2,
  X,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  AliasDto,
  HandBookmarkFolderDto,
  HandPreviewItemDto,
  OpenHandFn,
  StarredHandItemDto,
} from '../../api/types';
import type { ActiveSubjectInfo } from '../SubjectPickerModal';
import { useI18n } from '../../i18n';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../../config/edition';
import {
  fmtBb,
  fmtBuyin,
  fmtDate,
  fmtInt,
  fmtSignedBb,
  formatLabel,
  formatPositionLabel,
  isTournamentFormatKey,
  roomLabel,
} from '../../utils/format';
import { CardRow } from '../CardTile';
import { Modal } from '../Modal';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { PdSelect } from '../PdSelect';

type StarSortMode = 'starred_desc' | 'hand_date_desc' | 'pot_desc' | 'net_abs_desc';
type FolderScope = 'all' | 'unfiled' | number;

interface StarredHandsModalProps {
  open: boolean;
  onClose: () => void;
  dbKey: string;
  dbIdentity?: string;
  starredRev: number;
  currentSubject: ActiveSubjectInfo;
  aliases?: AliasDto[];
  bulochkaConnected?: boolean;
  onOpenHand: OpenHandFn;
  onUpdateStarNote: (handUid: number, note: string) => Promise<void> | void;
  onAssignStarFolder: (handUid: number, folderId: number | null) => Promise<void> | void;
  onFoldersChanged: () => void;
  onUnstar: (handUid: number) => Promise<void> | void;
  onClearAll: () => Promise<void> | void;
  onSendToVychitka?: (handUids: number[], spotLabel: string) => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function toHandPreview(
  item: StarredHandItemDto,
  overrideAliasId: number | null
): HandPreviewItemDto {
  return {
    hand_uid: item.hand_uid,
    room: item.room,
    game_type: item.game_type,
    position: item.position,
    player_name: item.player_name,
    hole_cards: item.hole_cards,
    board_cards: item.board_cards,
    pot_bb: item.pot_bb,
    net_bb: item.net_bb,
    timestamp_utc: item.timestamp_utc,
    target_player_id: item.target_player_id ?? null,
    alias_id: overrideAliasId,
  };
}

export const StarredHandsModal: React.FC<StarredHandsModalProps> = ({
  open,
  onClose,
  dbKey,
  dbIdentity,
  starredRev,
  currentSubject,
  aliases = [],
  bulochkaConnected = false,
  onOpenHand,
  onUpdateStarNote,
  onAssignStarFolder,
  onFoldersChanged,
  onUnstar,
  onClearAll,
  onSendToVychitka,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const trRef = useRef(tr);
  trRef.current = tr;
  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:]*$/, '') : '');
  const loadedNotesRef = useRef<Record<number, string>>({});
  const [items, setItems] = useState<StarredHandItemDto[]>([]);
  const [folders, setFolders] = useState<HandBookmarkFolderDto[]>([]);
  const [totalAll, setTotalAll] = useState(0);
  const [totalScope, setTotalScope] = useState(0);
  const [unfiledCount, setUnfiledCount] = useState(0);
  const [folderScope, setFolderScope] = useState<FolderScope>('all');
  const [staleCount, setStaleCount] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [search, setSearch] = useState('');
  const [sortMode, setSortMode] = useState<StarSortMode>('starred_desc');
  const [onlyCurrentSubject, setOnlyCurrentSubject] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [movingBulk, setMovingBulk] = useState(false);
  const [noteDrafts, setNoteDrafts] = useState<Record<number, string>>({});

  // Folder inline create / rename / confirm delete state
  const [creatingFolder, setCreatingFolder] = useState(false);
  const [newFolderName, setNewFolderName] = useState('');
  const [renamingFolderId, setRenamingFolderId] = useState<number | null>(null);
  const [renameDraft, setRenameDraft] = useState('');
  const [confirmDeleteFolderId, setConfirmDeleteFolderId] = useState<number | null>(null);
  const [folderBusy, setFolderBusy] = useState(false);

  const escapeRevertUidRef = useRef<number | null>(null);
  const noteEscapeUnregRef = useRef<(() => void) | null>(null);
  const folderInputEscapeUnregRef = useRef<(() => void) | null>(null);
  const newFolderInputRef = useRef<HTMLInputElement | null>(null);
  const renameFolderInputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    setFolderScope('all');
    loadedNotesRef.current = {};
  }, [stableDb]);

  useEffect(() => {
    if (!open) {
      noteEscapeUnregRef.current?.();
      noteEscapeUnregRef.current = null;
      folderInputEscapeUnregRef.current?.();
      folderInputEscapeUnregRef.current = null;
      setCreatingFolder(false);
      setNewFolderName('');
      setRenamingFolderId(null);
      setRenameDraft('');
      setConfirmDeleteFolderId(null);
    }
    return () => {
      noteEscapeUnregRef.current?.();
      noteEscapeUnregRef.current = null;
      folderInputEscapeUnregRef.current?.();
      folderInputEscapeUnregRef.current = null;
    };
  }, [open]);

  useEffect(() => {
    if (creatingFolder) {
      window.setTimeout(() => newFolderInputRef.current?.focus(), 0);
    }
  }, [creatingFolder]);

  useEffect(() => {
    if (renamingFolderId != null) {
      window.setTimeout(() => renameFolderInputRef.current?.focus(), 0);
    }
  }, [renamingFolderId]);

  const currentPlayerSpec =
    currentSubject.spec.kind === 'player' ? currentSubject.spec : null;
  const currentAliasSpec =
    currentSubject.spec.kind === 'alias' ? currentSubject.spec : null;
  const supportsSubjectFilter = Boolean(currentPlayerSpec || currentAliasSpec);

  const activeAliasObj = useMemo(() => {
    if (!currentAliasSpec) return null;
    return aliases.find((a) => a.alias_id === currentAliasSpec.alias_id) ?? null;
  }, [aliases, currentAliasSpec]);

  const activeAliasMemberIds = useMemo(() => {
    const s = new Set<number>();
    if (!activeAliasObj) return s;
    for (const m of activeAliasObj.members) {
      if (m.player_id != null && m.player_id > 0) s.add(m.player_id);
    }
    return s;
  }, [activeAliasObj]);

  const activeAliasMemberNames = useMemo(() => {
    const s = new Set<string>();
    if (!activeAliasObj) return s;
    for (const m of activeAliasObj.members) {
      const nm = (m.player_name || '').trim().toLowerCase();
      if (nm) s.add(nm);
    }
    return s;
  }, [activeAliasObj]);

  useEffect(() => {
    if (!supportsSubjectFilter && onlyCurrentSubject) {
      setOnlyCurrentSubject(false);
    }
  }, [supportsSubjectFilter, onlyCurrentSubject]);

  useEffect(() => {
    if (!open) {
      setConfirmClear(false);
      return;
    }
    const ctrl = new AbortController();
    setLoading(true);
    setError(null);
    const filterOpts =
      folderScope === 'unfiled'
        ? { unfiled: true }
        : typeof folderScope === 'number'
          ? { folderId: folderScope }
          : undefined;
    api
      .listStarredHands(2000, 0, filterOpts, ctrl.signal)
      .then((res) => {
        if (ctrl.signal.aborted) return;
        setItems(res.items);
        setFolders(res.folders ?? []);
        setTotalScope(res.total ?? res.items.length);
        setTotalAll(res.total_all ?? res.total);
        setUnfiledCount(res.unfiled_count ?? 0);
        setStaleCount(res.stale_count ?? 0);
        if (
          typeof folderScope === 'number' &&
          !(res.folders ?? []).some((f) => f.folder_id === folderScope)
        ) {
          setFolderScope('all');
        }
        setNoteDrafts((prev) => {
          const prevServer = loadedNotesRef.current;
          const nextServer: Record<number, string> = {};
          const nextDrafts: Record<number, string> = {};
          for (const it of res.items) {
            const srvNote = it.note ?? '';
            nextServer[it.hand_uid] = srvNote;
            const curDraft = prev[it.hand_uid];
            const prevBaseline = prevServer[it.hand_uid];
            const isDirty = curDraft !== undefined && prevBaseline !== undefined && curDraft !== prevBaseline;
            nextDrafts[it.hand_uid] = isDirty ? curDraft : srvNote;
          }
          loadedNotesRef.current = nextServer;
          return nextDrafts;
        });
      })
      .catch((err: unknown) => {
        if (ctrl.signal.aborted) return;
        setError(
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось загрузить избранные раздачи', 'Failed to load starred hands')
        );
      })
      .finally(() => {
        if (!ctrl.signal.aborted) setLoading(false);
      });
    return () => ctrl.abort();
  }, [open, stableDb, starredRev, folderScope]);

  const filteredItems = useMemo(() => {
    const q = search.trim().toLowerCase();
    const bareSubjectName = currentSubject.label.replace(/\s*\([^)]*\)\s*$/, '').trim().toLowerCase();
    const fullSubjectLower = currentSubject.label.trim().toLowerCase();
    const list = items.filter((it) => {
      if (onlyCurrentSubject && supportsSubjectFilter) {
        const pLower = it.player_name.trim().toLowerCase();
        if (currentPlayerSpec) {
          const pidMatch = it.target_player_id === currentPlayerSpec.player_id;
          const nameMatch =
            (Boolean(bareSubjectName) && pLower === bareSubjectName) ||
            (Boolean(fullSubjectLower) && pLower === fullSubjectLower);
          if (!pidMatch && !nameMatch) return false;
        } else if (currentAliasSpec) {
          const pidMatch =
            it.target_player_id != null && activeAliasMemberIds.has(it.target_player_id);
          const nameMatch = Boolean(pLower) && activeAliasMemberNames.has(pLower);
          if (!pidMatch && !nameMatch) return false;
        }
      }
      if (!q) return true;
      const uidStr = String(it.hand_uid);
      const hay = [
        `#${uidStr}`,
        uidStr,
        it.player_name,
        it.room,
        roomLabel(it.room),
        it.format,
        it.position,
        it.note,
        it.folder_name ?? '',
        it.hole_cards.join(' '),
        it.board_cards.join(' '),
      ]
        .join(' ')
        .toLowerCase();
      return hay.includes(q);
    });

    if (sortMode === 'starred_desc') return list;
    const sorted = [...list];
    sorted.sort((a, b) => {
      if (sortMode === 'hand_date_desc') {
        return b.timestamp_utc - a.timestamp_utc || b.hand_uid - a.hand_uid;
      }
      if (sortMode === 'pot_desc') {
        return b.pot_bb - a.pot_bb || b.hand_uid - a.hand_uid;
      }
      return Math.abs(b.net_bb) - Math.abs(a.net_bb) || b.hand_uid - a.hand_uid;
    });
    return sorted;
  }, [
    items,
    search,
    onlyCurrentSubject,
    supportsSubjectFilter,
    currentPlayerSpec,
    currentAliasSpec,
    activeAliasMemberIds,
    activeAliasMemberNames,
    currentSubject.label,
    sortMode,
  ]);

  const resolveAliasIdForRow = useCallback(
    (row: StarredHandItemDto): number | null => {
      if (!currentAliasSpec) return null;
      const pLower = (row.player_name || '').trim().toLowerCase();
      const belongsToAlias =
        row.target_player_id == null ||
        activeAliasMemberIds.has(row.target_player_id) ||
        (Boolean(pLower) && activeAliasMemberNames.has(pLower));
      return belongsToAlias ? currentAliasSpec.alias_id : null;
    },
    [currentAliasSpec, activeAliasMemberIds, activeAliasMemberNames]
  );

  const filteredUids = useMemo(
    () => filteredItems.map((it) => it.hand_uid),
    [filteredItems]
  );
  const filteredPreviews = useMemo(
    () => filteredItems.map((it) => toHandPreview(it, resolveAliasIdForRow(it))),
    [filteredItems, resolveAliasIdForRow]
  );

  const activeFolderObj = useMemo(
    () =>
      typeof folderScope === 'number'
        ? folders.find((f) => f.folder_id === folderScope) ?? null
        : null,
    [folderScope, folders]
  );

  const handleCreateFolder = useCallback(async () => {
    const trimmed = newFolderName.trim();
    if (!trimmed || folderBusy) return;
    setFolderBusy(true);
    try {
      const res = await api.createStarredFolder(trimmed);
      setFolders(res.folders);
      setTotalAll(res.total_all);
      setUnfiledCount(res.unfiled_count);
      setCreatingFolder(false);
      setNewFolderName('');
      setFolderScope(res.folder.folder_id);
      onFoldersChanged();
      onNotify?.(
        'good',
        tr(`Создана папка «${res.folder.name}»`, `Created folder "${res.folder.name}"`)
      );
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось создать папку', 'Failed to create folder')
      );
    } finally {
      setFolderBusy(false);
    }
  }, [folderBusy, newFolderName, onFoldersChanged, onNotify, tr]);

  const handleRenameFolder = useCallback(
    async (folderId: number) => {
      const trimmed = renameDraft.trim();
      if (!trimmed || folderBusy) return;
      setFolderBusy(true);
      try {
        const res = await api.renameStarredFolder(folderId, trimmed);
        setFolders(res.folders);
        setRenamingFolderId(null);
        setRenameDraft('');
        onFoldersChanged();
        onNotify?.(
          'good',
          tr(`Папка переименована: «${res.folder.name}»`, `Renamed folder to "${res.folder.name}"`)
        );
      } catch (err: unknown) {
        onNotify?.(
          'bad',
          err instanceof Error
            ? err.message
            : tr('Не удалось переименовать папку', 'Failed to rename folder')
        );
      } finally {
        setFolderBusy(false);
      }
    },
    [folderBusy, onFoldersChanged, onNotify, renameDraft, tr]
  );

  const handleDeleteFolder = useCallback(
    async (folderId: number) => {
      if (folderBusy) return;
      setFolderBusy(true);
      try {
        const res = await api.deleteStarredFolder(folderId);
        setFolders(res.folders);
        setTotalAll(res.total_all);
        setUnfiledCount(res.unfiled_count);
        setConfirmDeleteFolderId(null);
        if (folderScope === folderId) {
          setFolderScope('unfiled');
        }
        onFoldersChanged();
        onNotify?.(
          'info',
          tr(
            'Папка удалена — раздачи перенесены в «Без папки»',
            'Folder deleted — starred hands moved to Unfiled'
          )
        );
      } catch (err: unknown) {
        onNotify?.(
          'bad',
          err instanceof Error
            ? err.message
            : tr('Не удалось удалить папку', 'Failed to delete folder')
        );
      } finally {
        setFolderBusy(false);
      }
    },
    [folderBusy, folderScope, onFoldersChanged, onNotify, tr]
  );

  const handleBulkMoveVisible = useCallback(
    async (targetVal: string) => {
      if (filteredUids.length === 0 || movingBulk) return;
      const targetFolderId = targetVal === '__unfiled__' ? null : Number(targetVal);
      if (targetFolderId !== null && !Number.isFinite(targetFolderId)) return;
      setMovingBulk(true);
      try {
        const res = await api.moveStarredHands(filteredUids, targetFolderId);
        setFolders(res.folders);
        setTotalAll(res.total_all);
        setUnfiledCount(res.unfiled_count);
        onFoldersChanged();
        const label =
          targetFolderId == null
            ? tr('Без папки', 'Unfiled')
            : res.folders.find((f) => f.folder_id === targetFolderId)?.name ??
              tr('Папка', 'Folder');
        onNotify?.(
          'good',
          tr(
            `Перенесено раздач: ${fmtInt(res.moved)} → «${label}»`,
            `Moved ${fmtInt(res.moved)} hands → "${label}"`
          )
        );
      } catch (err: unknown) {
        onNotify?.(
          'bad',
          err instanceof Error
            ? err.message
            : tr('Не удалось перенести раздачи', 'Failed to move hands')
        );
      } finally {
        setMovingBulk(false);
      }
    },
    [filteredUids, movingBulk, onFoldersChanged, onNotify, tr]
  );

  const openRowInViewer = useCallback(
    (row: StarredHandItemDto) => {
      onClose();
      onOpenHand(
        row.hand_uid,
        filteredUids,
        filteredPreviews,
        row.target_player_id ?? null,
        null,
        resolveAliasIdForRow(row)
      );
    },
    [resolveAliasIdForRow, filteredPreviews, filteredUids, onClose, onOpenHand]
  );

  const handleReplayAll = useCallback(() => {
    const first = filteredItems[0];
    if (!first) return;
    openRowInViewer(first);
  }, [filteredItems, openRowInViewer]);

  const handleCopyHh = useCallback(async () => {
    if (filteredUids.length === 0 || exporting) return;
    setExporting(true);
    try {
      const res = await api.exportStarredHandsRaw(filteredUids);
      if (!res.text) {
        onNotify?.('info', tr('Нет доступного текста раздач', 'No hand histories to export'));
        return;
      }
      await navigator.clipboard.writeText(res.text);
      onNotify?.(
        'good',
        tr(
          `Скопировано раздач в буфер: ${fmtInt(res.count)}`,
          `Copied ${fmtInt(res.count)} hands to clipboard`
        )
      );
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось скопировать HH', 'Failed to copy HH')
      );
    } finally {
      setExporting(false);
    }
  }, [exporting, filteredUids, onNotify, tr]);

  const handleDownloadTxt = useCallback(async () => {
    if (filteredUids.length === 0 || exporting) return;
    setExporting(true);
    try {
      const res = await api.exportStarredHandsRaw(filteredUids);
      if (!res.text) {
        onNotify?.('info', tr('Нет доступного текста раздач', 'No hand histories to download'));
        return;
      }
      const d = new Date();
      const stamp = `${d.getFullYear()}${String(d.getMonth() + 1).padStart(2, '0')}${String(
        d.getDate()
      ).padStart(2, '0')}`;
      const blob = new Blob([res.text], { type: 'text/plain;charset=utf-8' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `starred_hands_${stamp}.txt`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      window.setTimeout(() => URL.revokeObjectURL(url), 1000);
      onNotify?.(
        'good',
        tr(
          `Скачан файл starred_hands_${stamp}.txt (${fmtInt(res.count)})`,
          `Downloaded starred_hands_${stamp}.txt (${fmtInt(res.count)})`
        )
      );
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось скачать файл раздач', 'Failed to download hands file')
      );
    } finally {
      setExporting(false);
    }
  }, [exporting, filteredUids, onNotify, tr]);

  const commitNote = useCallback(
    async (row: StarredHandItemDto, rawVal?: string) => {
      const nextTrimmed = (rawVal ?? noteDrafts[row.hand_uid] ?? row.note ?? '').trim();
      const prevTrimmed = (loadedNotesRef.current[row.hand_uid] ?? row.note ?? '').trim();
      if (nextTrimmed === prevTrimmed) return;
      loadedNotesRef.current[row.hand_uid] = nextTrimmed;
      setItems((prev) =>
        prev.map((x) =>
          x.hand_uid === row.hand_uid ? { ...x, note: nextTrimmed } : x
        )
      );
      try {
        await onUpdateStarNote(row.hand_uid, nextTrimmed);
      } catch (err) {
        loadedNotesRef.current[row.hand_uid] = prevTrimmed;
        throw err;
      }
    },
    [noteDrafts, onUpdateStarNote]
  );

  const rowFolderOptions = useMemo(
    () => [
      { value: '__unfiled__', label: tr('Без папки', 'Unfiled') },
      ...folders.map((f) => ({ value: String(f.folder_id), label: f.name })),
    ],
    [folders, tr]
  );

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="xl"
      noBodyPadding
      title={
        <div className="hv-title">
          <Star size={16} style={{ color: 'var(--accent)', flex: 'none' }} fill="currentColor" />
          <span>{tr('Избранные раздачи', 'Starred Hands')}</span>
          <span className="pd-badge gold num">{fmtInt(totalAll)}</span>
          {activeFolderObj ? (
            <span className="pd-badge">
              <Folder size={11} style={{ marginRight: 4 }} />
              {activeFolderObj.name}
            </span>
          ) : folderScope === 'unfiled' ? (
            <span className="pd-badge">{tr('Без папки', 'Unfiled')}</span>
          ) : null}
          {staleCount > 0 ? (
            <span className="dim num" style={{ fontSize: 12 }}>
              {tr(`недоступно: ${fmtInt(staleCount)}`, `unavailable: ${fmtInt(staleCount)}`)}
            </span>
          ) : null}
        </div>
      }
      headerExtra={
        totalAll > 0 ? (
          <button
            type="button"
            className="pd-btn sm primary"
            data-testid="starred-replay-all-btn"
            disabled={filteredItems.length === 0}
            onClick={handleReplayAll}
          >
            <Play size={13} />
            {tr(
              `Смотреть (${fmtInt(filteredItems.length)})`,
              `Replay (${fmtInt(filteredItems.length)})`
            )}
          </button>
        ) : null
      }
    >
      <div className="pd-star-modal-shell">
        <div className="pd-star-toolbar">
          <div className="pd-star-search-wrap">
            <Search size={14} className="faint" style={{ flex: 'none' }} />
            <input
              type="text"
              className="pd-star-search-input"
              data-testid="starred-search-input"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder={tr(
                'Поиск по нику, руму, заметке, папке, картам или #UID…',
                'Search player, room, note, folder, cards, or #UID…'
              )}
              aria-label={tr('Поиск по избранным раздачам', 'Search starred hands')}
            />
          </div>

          <div className="pd-star-controls">
            {filteredItems.length > 0 ? (
              <div className="pd-star-actions">
                <button
                  type="button"
                  className="pd-btn sm"
                  data-testid="starred-copy-hh-btn"
                  disabled={filteredItems.length === 0 || exporting}
                  onClick={() => void handleCopyHh()}
                  title={tr('Скопировать текст всех отфильтрованных раздач', 'Copy raw hand histories')}
                >
                  <Copy size={13} />
                  {tr('Копировать HH', 'Copy HH')}
                </button>
                <button
                  type="button"
                  className="pd-btn sm"
                  data-testid="starred-download-btn"
                  disabled={filteredItems.length === 0 || exporting}
                  onClick={() => void handleDownloadTxt()}
                  title={tr('Сохранить в .txt файл', 'Save as .txt')}
                >
                  <Download size={13} />
                  {tr('Скачать .txt', 'Download .txt')}
                </button>
                {folders.length > 0 ? (
                  <div style={{ width: 170, maxWidth: '100%' }}>
                    <PdSelect<string>
                      size="sm"
                      fullWidth
                      testId="starred-bulk-move-select"
                      ariaLabel={tr('Перенести видимые раздачи в папку', 'Move visible hands to folder')}
                      value=""
                      placeholder={tr('Перенести видимые…', 'Move visible…')}
                      disabled={movingBulk}
                      onChange={(val) => void handleBulkMoveVisible(val)}
                      options={rowFolderOptions}
                    />
                  </div>
                ) : null}
                {!IS_OFFLINE_BUILD && !isOfflineEdition() && bulochkaConnected && filteredUids.length > 0 && onSendToVychitka ? (
                  <button
                    type="button"
                    className="pd-btn sm"
                    data-testid="starred-vychitka-btn"
                    onClick={() => {
                      onClose();
                      onSendToVychitka(
                        filteredUids,
                        activeFolderObj
                          ? `${activeFolderObj.name} (${fmtInt(filteredUids.length)})`
                          : tr(
                              `Избранные раздачи (${fmtInt(filteredUids.length)})`,
                              `Starred hands (${fmtInt(filteredUids.length)})`
                            )
                      );
                    }}
                  >
                    <Sparkles size={13} style={{ color: 'var(--accent)' }} />
                    {tr('На вычитку', 'Send to Vychitka')}
                  </button>
                ) : null}
              </div>
            ) : null}

            {supportsSubjectFilter ? (
              <button
                type="button"
                className={`pd-btn sm ${onlyCurrentSubject ? 'active' : ''}`}
                data-testid="starred-subject-toggle"
                onClick={() => setOnlyCurrentSubject((v) => !v)}
                style={{
                  maxWidth: 220,
                  minWidth: 0,
                }}
                title={`${tr('Показать только раздачи субъекта:', 'Filter to current subject:')} ${currentSubject.label}`}
              >
                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', minWidth: 0 }}>
                  {tr('Только', 'Only')} {currentSubject.label}
                </span>
              </button>
            ) : null}

            <div style={{ width: 185, maxWidth: '100%' }}>
              <PdSelect<StarSortMode>
                size="sm"
                fullWidth
                ariaLabel={tr('Сортировка избранных', 'Sort starred hands')}
                value={sortMode}
                onChange={setSortMode}
                options={[
                  {
                    value: 'starred_desc',
                    label: tr('Недавно отмеченные', 'Recently starred'),
                  },
                  {
                    value: 'hand_date_desc',
                    label: tr('Дата раздачи', 'Hand date'),
                  },
                  {
                    value: 'pot_desc',
                    label: tr('Банк (bb)', 'Pot (bb)'),
                  },
                  {
                    value: 'net_abs_desc',
                    label: '|Net bb|',
                  },
                ]}
              />
            </div>

            {totalAll > 0 || staleCount > 0 ? (
              confirmClear ? (
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                  <button
                    type="button"
                    className="pd-btn sm danger"
                    data-testid="starred-clear-confirm-btn"
                    onClick={() => {
                      setConfirmClear(false);
                      void onClearAll();
                    }}
                  >
                    {tr('Подтвердить очистку', 'Confirm clear')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn sm ghost"
                    onClick={() => setConfirmClear(false)}
                  >
                    {tr('Отмена', 'Cancel')}
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  className="pd-btn sm ghost"
                  data-testid="starred-clear-btn"
                  onClick={() => setConfirmClear(true)}
                >
                  <Trash2 size={13} />
                  {tr('Очистить все', 'Clear all')}
                </button>
              )
            ) : null}
          </div>
        </div>

        <div className="pd-star-layout">
          <aside className="pd-star-folders" aria-label={tr('Папки избранного', 'Starred folders')}>
            <div className="pd-star-folders-pills">
              <button
                type="button"
                className={`pd-star-folder-btn ${folderScope === 'all' ? 'active' : ''}`}
                data-testid="starred-folder-all"
                onClick={() => setFolderScope('all')}
              >
                <Star size={13} />
                <span className="pd-star-folder-name">{tr('Все отмеченные', 'All starred')}</span>
                <span className="pd-star-folder-cnt num">{fmtInt(totalAll)}</span>
              </button>

              <button
                type="button"
                className={`pd-star-folder-btn ${folderScope === 'unfiled' ? 'active' : ''}`}
                data-testid="starred-folder-unfiled"
                onClick={() => setFolderScope('unfiled')}
              >
                <Folder size={13} />
                <span className="pd-star-folder-name">{tr('Без папки', 'Unfiled')}</span>
                <span className="pd-star-folder-cnt num">{fmtInt(unfiledCount)}</span>
              </button>

              {folders.map((f) => {
                const isRenaming = renamingFolderId === f.folder_id;
                const isConfirmDel = confirmDeleteFolderId === f.folder_id;
                if (isRenaming) {
                  return (
                    <div key={f.folder_id} className="pd-star-folder-edit">
                      <input
                        ref={renameFolderInputRef}
                        type="text"
                        className="pd-input xs pd-star-folder-input"
                        data-testid={`starred-rename-folder-input-${f.folder_id}`}
                        value={renameDraft}
                        maxLength={120}
                        disabled={folderBusy}
                        onFocus={() => {
                          folderInputEscapeUnregRef.current?.();
                          folderInputEscapeUnregRef.current = registerEscapeHandler(() => {
                            setRenamingFolderId(null);
                            setRenameDraft('');
                          });
                        }}
                        onBlur={() => {
                          folderInputEscapeUnregRef.current?.();
                          folderInputEscapeUnregRef.current = null;
                        }}
                        onChange={(e) => setRenameDraft(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter') {
                            e.preventDefault();
                            void handleRenameFolder(f.folder_id);
                          } else if (e.key === 'Escape') {
                            e.stopPropagation();
                            folderInputEscapeUnregRef.current?.();
                            folderInputEscapeUnregRef.current = null;
                            setRenamingFolderId(null);
                            setRenameDraft('');
                          }
                        }}
                      />
                      <button
                        type="button"
                        className="pd-btn xs primary icon-only"
                        data-testid={`starred-rename-folder-save-${f.folder_id}`}
                        disabled={!renameDraft.trim() || folderBusy}
                        onClick={() => void handleRenameFolder(f.folder_id)}
                        title={tr('Сохранить', 'Save')}
                      >
                        <Check size={12} />
                      </button>
                      <button
                        type="button"
                        className="pd-btn xs ghost icon-only"
                        onClick={() => {
                          setRenamingFolderId(null);
                          setRenameDraft('');
                        }}
                        title={tr('Отмена', 'Cancel')}
                      >
                        <X size={12} />
                      </button>
                    </div>
                  );
                }

                if (isConfirmDel) {
                  return (
                    <div
                      key={f.folder_id}
                      className="pd-star-folder-del-confirm"
                      data-testid={`starred-delete-folder-confirm-${f.folder_id}`}
                    >
                      <div className="pd-star-folder-del-text">
                        {tr(
                          `Удалить «${f.name}»? Раздачи останутся в «Без папки».`,
                          `Delete "${f.name}"? Hands stay in Unfiled.`
                        )}
                      </div>
                      <div className="pd-star-folder-del-actions">
                        <button
                          type="button"
                          className="pd-btn xs danger"
                          data-testid={`starred-delete-folder-yes-${f.folder_id}`}
                          disabled={folderBusy}
                          onClick={() => void handleDeleteFolder(f.folder_id)}
                        >
                          {tr('Удалить', 'Delete')}
                        </button>
                        <button
                          type="button"
                          className="pd-btn xs ghost"
                          onClick={() => setConfirmDeleteFolderId(null)}
                        >
                          {tr('Отмена', 'Cancel')}
                        </button>
                      </div>
                    </div>
                  );
                }

                return (
                  <div
                    key={f.folder_id}
                    className={`pd-star-folder-item ${folderScope === f.folder_id ? 'active' : ''}`}
                  >
                    <button
                      type="button"
                      className={`pd-star-folder-btn ${folderScope === f.folder_id ? 'active' : ''}`}
                      data-testid={`starred-folder-item-${f.folder_id}`}
                      onClick={() => setFolderScope(f.folder_id)}
                    >
                      <Folder size={13} />
                      <span className="pd-star-folder-name" title={f.name}>
                        {f.name}
                      </span>
                      <span className="pd-star-folder-cnt num">{fmtInt(f.count)}</span>
                    </button>
                    <div className="pd-star-folder-tools">
                      <button
                        type="button"
                        className="pd-star-folder-tool"
                        data-testid={`starred-rename-folder-btn-${f.folder_id}`}
                        title={tr('Переименовать папку', 'Rename folder')}
                        aria-label={tr(`Переименовать папку ${f.name}`, `Rename ${f.name}`)}
                        onClick={() => {
                          setConfirmDeleteFolderId(null);
                          setCreatingFolder(false);
                          setRenamingFolderId(f.folder_id);
                          setRenameDraft(f.name);
                        }}
                      >
                        <Pencil size={11} />
                      </button>
                      <button
                        type="button"
                        className="pd-star-folder-tool danger"
                        data-testid={`starred-delete-folder-btn-${f.folder_id}`}
                        title={tr(
                          'Удалить папку (раздачи останутся в «Без папки»)',
                          'Delete folder (hands stay in Unfiled)'
                        )}
                        aria-label={tr(`Удалить папку ${f.name}`, `Delete ${f.name}`)}
                        onClick={() => {
                          setRenamingFolderId(null);
                          setCreatingFolder(false);
                          setConfirmDeleteFolderId(f.folder_id);
                        }}
                      >
                        <Trash2 size={11} />
                      </button>
                    </div>
                  </div>
                );
              })}

              {creatingFolder ? (
                <div className="pd-star-folder-edit" data-testid="starred-new-folder-box">
                  <input
                    ref={newFolderInputRef}
                    type="text"
                    className="pd-input xs pd-star-folder-input"
                    data-testid="starred-new-folder-input"
                    value={newFolderName}
                    maxLength={120}
                    disabled={folderBusy}
                    placeholder={tr('Название папки…', 'Folder name…')}
                    onFocus={() => {
                      folderInputEscapeUnregRef.current?.();
                      folderInputEscapeUnregRef.current = registerEscapeHandler(() => {
                        setCreatingFolder(false);
                        setNewFolderName('');
                      });
                    }}
                    onBlur={() => {
                      folderInputEscapeUnregRef.current?.();
                      folderInputEscapeUnregRef.current = null;
                    }}
                    onChange={(e) => setNewFolderName(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        e.preventDefault();
                        void handleCreateFolder();
                      } else if (e.key === 'Escape') {
                        e.stopPropagation();
                        folderInputEscapeUnregRef.current?.();
                        folderInputEscapeUnregRef.current = null;
                        setCreatingFolder(false);
                        setNewFolderName('');
                      }
                    }}
                  />
                  <button
                    type="button"
                    className="pd-btn xs primary icon-only"
                    data-testid="starred-new-folder-save"
                    disabled={!newFolderName.trim() || folderBusy}
                    onClick={() => void handleCreateFolder()}
                    title={tr('Создать', 'Create')}
                  >
                    <Check size={12} />
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    onClick={() => {
                      setCreatingFolder(false);
                      setNewFolderName('');
                    }}
                    title={tr('Отмена', 'Cancel')}
                  >
                    <X size={12} />
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  className="pd-star-folder-add-btn"
                  data-testid="starred-new-folder-btn"
                  onClick={() => {
                    setRenamingFolderId(null);
                    setConfirmDeleteFolderId(null);
                    setNewFolderName('');
                    setCreatingFolder(true);
                  }}
                >
                  <FolderPlus size={13} />
                  <span>{tr('+ Новая папка', '+ New folder')}</span>
                </button>
              )}
            </div>
          </aside>

          <div className="pd-star-list-wrap">
            {loading && items.length === 0 ? (
              <div className="pd-star-empty">
                <span className="dim">{tr('Загрузка избранных раздач…', 'Loading starred hands…')}</span>
              </div>
            ) : error ? (
              <div className="pd-star-empty">
                <span style={{ color: 'var(--a-allin)' }}>{error}</span>
              </div>
            ) : filteredItems.length === 0 ? (
              <div className="pd-star-empty" data-testid="starred-empty-state">
                <Star size={28} style={{ color: 'var(--accent)', opacity: 0.7 }} />
                <b>
                  {totalAll === 0
                    ? tr('Пока нет отмеченных раздач', 'No starred hands yet')
                    : items.length === 0
                      ? tr('В этой папке пока пусто', 'No hands in this folder yet')
                      : tr('Ничего не найдено по фильтру', 'No matching starred hands')}
                </b>
                <p className="dim" style={{ maxWidth: 460, textAlign: 'center', margin: 0 }}>
                  {totalAll === 0
                    ? tr(
                        'Нажмите ★ или клавишу M в любой раздаче — она сохранится в базе и останется здесь даже после перезапуска программы.',
                        'Click ★ or press M inside any hand — it is saved to the database and stays here across restarts.'
                      )
                    : items.length === 0
                      ? tr(
                          'Выберите папку прямо внутри раздачи (рядом со ★) или перенесите раздачи сюда из «Все отмеченные».',
                          'Assign a folder directly inside any hand (next to ★) or move hands here from All Starred.'
                        )
                      : tr(
                          'Сбросьте строку поиска или переключите фильтр субъекта, чтобы увидеть раздачи.',
                          'Clear the search query or subject toggle to show starred hands.'
                        )}
                </p>
              </div>
            ) : (
              <div className="pd-star-list" data-testid="starred-hands-list">
                {totalScope > items.length ? (
                  <div
                    className="pd-badge gold"
                    data-testid="starred-limit-warning"
                    style={{
                      fontSize: 11.5,
                      marginBottom: 8,
                      display: 'inline-flex',
                      alignItems: 'center',
                      gap: 6,
                    }}
                  >
                    {tr(
                      `Показаны последние ${fmtInt(items.length)} из ${fmtInt(totalScope)} отмеченных раздач в этом разделе — используйте папки или поиск.`,
                      `Showing latest ${fmtInt(items.length)} of ${fmtInt(totalScope)} starred hands in this scope — use folders or search to narrow down.`
                    )}
                  </div>
                ) : null}
                {filteredItems.map((row) => {
                  const showBuyin =
                    isTournamentFormatKey(row.format) && row.buyin_known;
                  const draft = noteDrafts[row.hand_uid] ?? row.note ?? '';
                  return (
                    <div
                      key={row.hand_uid}
                      role="button"
                      tabIndex={0}
                      className="pd-star-row"
                      data-testid={`starred-row-${row.hand_uid}`}
                      onClick={() => openRowInViewer(row)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' || e.key === ' ') {
                          e.preventDefault();
                          openRowInViewer(row);
                        }
                      }}
                    >
                      <div className="pd-star-row-main">
                        <div className="pd-star-row-meta">
                          <span className="pd-badge gold num">#{row.hand_uid}</span>
                          <span className="dim num" style={{ fontSize: 12 }}>
                            {fmtDate(row.timestamp_utc, true, lang)}
                          </span>
                          <span className="pd-badge">{roomLabel(row.room)}</span>
                          <span className="pd-badge">{formatLabel(row.format, lang)}</span>
                          {showBuyin ? (
                            <span className="pd-badge num">
                              {fmtBuyin(
                                row.buyin_cents,
                                row.buyin_currency,
                                row.buyin_known,
                                row.buyin_usd_cents,
                                lang
                              )}
                            </span>
                          ) : null}
                          {row.folder_name ? (
                            <span className="pd-badge" data-testid={`starred-row-folder-badge-${row.hand_uid}`}>
                              <Folder size={10} style={{ marginRight: 4 }} />
                              {row.folder_name}
                            </span>
                          ) : null}
                        </div>

                        <div className="pd-star-row-cards">
                          <div className="pd-star-player">
                            <span className="pd-badge">{formatPositionLabel(row.position) || '—'}</span>
                            <b className="pd-star-player-name">{row.player_name || '—'}</b>
                          </div>

                          {row.hole_cards.length > 0 ? (
                            <CardRow cards={row.hole_cards} width={22} flat tight />
                          ) : (
                            <span className="faint" style={{ fontSize: 12 }}>
                              {tr('карты скрыты', 'cards hidden')}
                            </span>
                          )}

                          {row.board_cards.length > 0 ? (
                            <div className="pd-star-board">
                              <span className="faint" style={{ fontSize: 11 }}>
                                {tr('Борд', 'Board')}
                              </span>
                              <CardRow cards={row.board_cards.slice(0, 5)} width={18} flat tight />
                            </div>
                          ) : null}
                        </div>
                      </div>

                      <div
                        className="pd-star-row-right"
                        onClick={(e) => e.stopPropagation()}
                        onKeyDown={(e) => e.stopPropagation()}
                      >
                        <div className="pd-star-metrics">
                          <span className="dim num" style={{ fontSize: 12 }}>
                            {tr('Банк', 'Pot')} {fmtBb(row.pot_bb, 1)}
                          </span>
                          <span
                            className="num"
                            style={{
                              fontWeight: 700,
                              fontSize: 13,
                              color: row.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)',
                            }}
                          >
                            {fmtSignedBb(row.net_bb, 1)}
                          </span>
                        </div>

                        <div className="pd-star-row-folder-pick">
                          <PdSelect<string>
                            size="xs"
                            fullWidth
                            testId={`starred-row-folder-${row.hand_uid}`}
                            ariaLabel={tr(
                              `Папка для раздачи #${row.hand_uid}`,
                              `Folder for hand #${row.hand_uid}`
                            )}
                            value={row.folder_id != null ? String(row.folder_id) : '__unfiled__'}
                            onChange={(val) => {
                              const nextFid = val === '__unfiled__' ? null : Number(val);
                              if (nextFid !== null && !Number.isFinite(nextFid)) return;
                              const nextName =
                                nextFid == null
                                  ? null
                                  : folders.find((f) => f.folder_id === nextFid)?.name ?? null;
                              setItems((prev) =>
                                prev.map((x) =>
                                  x.hand_uid === row.hand_uid
                                    ? { ...x, folder_id: nextFid, folder_name: nextName }
                                    : x
                                )
                              );
                              void onAssignStarFolder(row.hand_uid, nextFid);
                            }}
                            options={rowFolderOptions}
                          />
                        </div>

                        <input
                          type="text"
                          className="pd-input sm pd-star-note-input"
                          data-testid="starred-note-input"
                          value={draft}
                          maxLength={500}
                          placeholder={tr('Заметка к раздаче…', 'Hand note…')}
                          aria-label={tr(
                            `Заметка к раздаче #${row.hand_uid}`,
                            `Note for hand #${row.hand_uid}`
                          )}
                          onFocus={(e) => {
                            if (escapeRevertUidRef.current === row.hand_uid) {
                              escapeRevertUidRef.current = null;
                            }
                            const inputEl = e.currentTarget;
                            const uid = row.hand_uid;
                            const savedNote = row.note ?? '';
                            noteEscapeUnregRef.current?.();
                            noteEscapeUnregRef.current = registerEscapeHandler(() => {
                              escapeRevertUidRef.current = uid;
                              setNoteDrafts((prev) => ({ ...prev, [uid]: savedNote }));
                              inputEl.blur();
                            });
                          }}
                          onChange={(e) => {
                            const v = e.target.value;
                            setNoteDrafts((prev) => ({ ...prev, [row.hand_uid]: v }));
                          }}
                          onBlur={(e) => {
                            noteEscapeUnregRef.current?.();
                            noteEscapeUnregRef.current = null;
                            if (escapeRevertUidRef.current === row.hand_uid) {
                              escapeRevertUidRef.current = null;
                              return;
                            }
                            void commitNote(row, e.currentTarget.value);
                          }}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter') {
                              e.preventDefault();
                              if (escapeRevertUidRef.current === row.hand_uid) {
                                escapeRevertUidRef.current = null;
                              }
                              noteEscapeUnregRef.current?.();
                              noteEscapeUnregRef.current = null;
                              e.currentTarget.blur();
                            } else if (e.key === 'Escape') {
                              e.stopPropagation();
                              escapeRevertUidRef.current = row.hand_uid;
                              noteEscapeUnregRef.current?.();
                              noteEscapeUnregRef.current = null;
                              setNoteDrafts((prev) => ({
                                ...prev,
                                [row.hand_uid]: row.note ?? '',
                              }));
                              e.currentTarget.blur();
                            }
                          }}
                        />

                        <button
                          type="button"
                          className="pd-btn sm active icon-only"
                          data-testid="starred-unstar-btn"
                          title={tr('Убрать из избранного', 'Remove star')}
                          aria-label={tr(
                            `Убрать раздачу #${row.hand_uid} из избранного`,
                            `Remove hand #${row.hand_uid} from starred`
                          )}
                          onClick={() => void onUnstar(row.hand_uid)}
                        >
                          <Star size={14} fill="currentColor" />
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      </div>
    </Modal>
  );
};
