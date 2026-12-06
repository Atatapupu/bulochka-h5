import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Copy,
  Download,
  Play,
  Search,
  Sparkles,
  Star,
  Trash2,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  HandPreviewItemDto,
  OpenHandFn,
  StarredHandItemDto,
} from '../../api/types';
import type { ActiveSubjectInfo } from '../SubjectPickerModal';
import { useI18n } from '../../i18n';
import {
  fmtBb,
  fmtBuyin,
  fmtDate,
  fmtInt,
  fmtSignedBb,
  formatLabel,
  isTournamentFormatKey,
  roomLabel,
} from '../../utils/format';
import { CardRow } from '../CardTile';
import { Modal } from '../Modal';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { PdSelect } from '../PdSelect';

type StarSortMode = 'starred_desc' | 'hand_date_desc' | 'pot_desc' | 'net_abs_desc';

interface StarredHandsModalProps {
  open: boolean;
  onClose: () => void;
  dbKey: string;
  starredRev: number;
  currentSubject: ActiveSubjectInfo;
  bulochkaConnected?: boolean;
  onOpenHand: OpenHandFn;
  onUpdateStarNote: (handUid: number, note: string) => Promise<void> | void;
  onUnstar: (handUid: number) => Promise<void> | void;
  onClearAll: () => Promise<void> | void;
  onSendToVychitka?: (handUids: number[], spotLabel: string) => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function toHandPreview(item: StarredHandItemDto): HandPreviewItemDto {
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
  };
}

export const StarredHandsModal: React.FC<StarredHandsModalProps> = ({
  open,
  onClose,
  dbKey,
  starredRev,
  currentSubject,
  bulochkaConnected = false,
  onOpenHand,
  onUpdateStarNote,
  onUnstar,
  onClearAll,
  onSendToVychitka,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [items, setItems] = useState<StarredHandItemDto[]>([]);
  const [staleCount, setStaleCount] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [search, setSearch] = useState('');
  const [sortMode, setSortMode] = useState<StarSortMode>('starred_desc');
  const [onlyCurrentSubject, setOnlyCurrentSubject] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [noteDrafts, setNoteDrafts] = useState<Record<number, string>>({});
  const escapeRevertUidRef = useRef<number | null>(null);
  const noteEscapeUnregRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    if (!open) {
      noteEscapeUnregRef.current?.();
      noteEscapeUnregRef.current = null;
    }
    return () => {
      noteEscapeUnregRef.current?.();
      noteEscapeUnregRef.current = null;
    };
  }, [open]);

  const currentPlayerSpec =
    currentSubject.spec.kind === 'player' ? currentSubject.spec : null;

  useEffect(() => {
    if (!currentPlayerSpec && onlyCurrentSubject) {
      setOnlyCurrentSubject(false);
    }
  }, [currentPlayerSpec, onlyCurrentSubject]);

  useEffect(() => {
    if (!open) {
      setConfirmClear(false);
      return;
    }
    const ctrl = new AbortController();
    setLoading(true);
    setError(null);
    api
      .listStarredHands(2000, 0, ctrl.signal)
      .then((res) => {
        if (ctrl.signal.aborted) return;
        setItems(res.items);
        setStaleCount(res.stale_count ?? 0);
        const drafts: Record<number, string> = {};
        for (const it of res.items) drafts[it.hand_uid] = it.note ?? '';
        setNoteDrafts(drafts);
      })
      .catch((err: unknown) => {
        if (ctrl.signal.aborted) return;
        setError(
          err instanceof Error
            ? err.message
            : tr('Не удалось загрузить избранные раздачи', 'Failed to load starred hands')
        );
      })
      .finally(() => {
        if (!ctrl.signal.aborted) setLoading(false);
      });
    return () => ctrl.abort();
  }, [open, dbKey, starredRev, tr]);

  const filteredItems = useMemo(() => {
    const q = search.trim().toLowerCase();
    const list = items.filter((it) => {
      if (onlyCurrentSubject && currentPlayerSpec) {
        const pidMatch = it.target_player_id === currentPlayerSpec.player_id;
        const nameMatch =
          Boolean(currentSubject.label) &&
          it.player_name.toLowerCase() === currentSubject.label.toLowerCase();
        if (!pidMatch && !nameMatch) return false;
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
  }, [items, search, onlyCurrentSubject, currentPlayerSpec, currentSubject.label, sortMode]);

  const filteredUids = useMemo(
    () => filteredItems.map((it) => it.hand_uid),
    [filteredItems]
  );
  const filteredPreviews = useMemo(
    () => filteredItems.map(toHandPreview),
    [filteredItems]
  );

  const openRowInViewer = useCallback(
    (row: StarredHandItemDto) => {
      onClose();
      onOpenHand(
        row.hand_uid,
        filteredUids,
        filteredPreviews,
        row.target_player_id ?? null
      );
    },
    [filteredPreviews, filteredUids, onClose, onOpenHand]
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
      const prevTrimmed = (row.note ?? '').trim();
      if (nextTrimmed === prevTrimmed) return;
      setItems((prev) =>
        prev.map((x) =>
          x.hand_uid === row.hand_uid ? { ...x, note: nextTrimmed } : x
        )
      );
      await onUpdateStarNote(row.hand_uid, nextTrimmed);
    },
    [noteDrafts, onUpdateStarNote]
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
          <span className="pd-badge gold num">{fmtInt(items.length)}</span>
          {staleCount > 0 ? (
            <span className="dim num" style={{ fontSize: 12 }}>
              {tr(`недоступно: ${fmtInt(staleCount)}`, `unavailable: ${fmtInt(staleCount)}`)}
            </span>
          ) : null}
        </div>
      }
      headerExtra={
        items.length > 0 ? (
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
                'Поиск по нику, руму, заметке, картам или #UID…',
                'Search player, room, note, cards, or #UID…'
              )}
              aria-label={tr('Поиск по избранным раздачам', 'Search starred hands')}
            />
          </div>

          <div className="pd-star-controls">
            {items.length > 0 || staleCount > 0 ? (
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
                {bulochkaConnected && filteredUids.length > 0 && onSendToVychitka ? (
                  <button
                    type="button"
                    className="pd-btn sm"
                    data-testid="starred-vychitka-btn"
                    onClick={() => {
                      onClose();
                      onSendToVychitka(
                        filteredUids,
                        tr(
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

            {currentPlayerSpec ? (
              <button
                type="button"
                className={`pd-btn sm ${onlyCurrentSubject ? 'active' : ''}`}
                data-testid="starred-subject-toggle"
                onClick={() => setOnlyCurrentSubject((v) => !v)}
                title={tr(
                  'Показать только раздачи текущего выбранного игрока',
                  'Filter to currently selected player'
                )}
              >
                {tr('Только', 'Only')} {currentSubject.label}
              </button>
            ) : null}

            <div style={{ width: 195, maxWidth: '100%' }}>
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

            {items.length > 0 || staleCount > 0 ? (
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
                {items.length === 0
                  ? tr('Пока нет отмеченных раздач', 'No starred hands yet')
                  : tr('Ничего не найдено по фильтру', 'No matching starred hands')}
              </b>
              <p className="dim" style={{ maxWidth: 460, textAlign: 'center', margin: 0 }}>
                {items.length === 0
                  ? tr(
                      'Нажмите ★ или клавишу M в любой раздаче — она сохранится в базе и останется здесь даже после перезапуска программы.',
                      'Click ★ or press M inside any hand — it is saved to the database and stays here across restarts.'
                    )
                  : tr(
                      'Сбросьте строку поиска или переключите фильтр субъекта, чтобы увидеть все отмеченные раздачи в базе.',
                      'Clear the search query or subject toggle to show all starred hands in this database.'
                    )}
              </p>
            </div>
          ) : (
            <div className="pd-star-list" data-testid="starred-hands-list">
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
                      </div>

                      <div className="pd-star-row-cards">
                        <div className="pd-star-player">
                          <span className="pd-badge">{row.position || '—'}</span>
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
                            void commitNote(row, e.currentTarget.value);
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
    </Modal>
  );
};
