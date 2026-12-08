import React, { useEffect, useMemo, useRef, useState } from 'react';
import { ExternalLink, Plus, Search, Users } from 'lucide-react';
import { api } from '../api/client';
import type { AliasDto, CohortDto, PlayerDto, SubjectSpec } from '../api/types';
import { useI18n } from '../i18n';
import { fmtInt, fmtPct, fmtSigned, roomLabel } from '../utils/format';
import { ALIAS_ROOM_OPTIONS, AliasEditorModal } from './AliasEditorModal';
import { AliasListPane } from './AliasListPane';
import { H2nAliasImportModal } from './H2nAliasImportModal';
import { Modal } from './Modal';
import { PdSelect } from './PdSelect';

export interface ActiveSubjectInfo {
  spec: SubjectSpec;
  label: string;
  kindLabel: string;
  hands?: number;
}

interface SubjectPickerModalProps {
  open: boolean;
  onClose: () => void;
  dbKey: string;
  activeSubject?: ActiveSubjectInfo;
  h2nConfigPath?: string;
  onChangeH2nConfigPath?: (next: string) => void;
  aliases: AliasDto[];
  cohorts: CohortDto[];
  onSelect: (info: ActiveSubjectInfo) => void;
  onDetachSubject?: (info: ActiveSubjectInfo) => void;
  onSubjectsChanged?: () => Promise<void>;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

const PAGE_SIZE = 80;

export const SubjectPickerModal: React.FC<SubjectPickerModalProps> = ({
  open,
  onClose,
  dbKey,
  activeSubject,
  h2nConfigPath = '',
  onChangeH2nConfigPath,
  aliases,
  cohorts,
  onSelect,
  onDetachSubject,
  onSubjectsChanged,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [tab, setTab] = useState<'players' | 'aliases' | 'cohorts'>('players');
  const [q, setQ] = useState('');
  const [roomFilter, setRoomFilter] = useState('');
  const [players, setPlayers] = useState<PlayerDto[]>([]);
  const [total, setTotal] = useState(0);
  const [offset, setOffset] = useState(0);
  const [loading, setLoading] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [h2nImportOpen, setH2nImportOpen] = useState(false);
  const loadMoreAbortRef = useRef<AbortController | null>(null);

  // Built-in multi-room Alias Creator / Editor right inside the Subject Picker
  const [aliasEditorOpen, setAliasEditorOpen] = useState(false);
  const [editingAlias, setEditingAlias] = useState<AliasDto | null>(null);

  const activeAliasId = activeSubject?.spec.kind === 'alias' ? activeSubject.spec.alias_id : null;
  const activeAliasIdRef = useRef(activeAliasId);
  activeAliasIdRef.current = activeAliasId;

  // Reset search & smart initial tab on fresh open or DB switch
  useEffect(() => {
    if (open) {
      setQ('');
      setRoomFilter('');
      setOffset(0);
      setTab(activeAliasIdRef.current != null ? 'aliases' : 'players');
      setLoading(true);
    }
  }, [open, dbKey]);

  const selectAlias = (a: AliasDto) => {
    onSelect({
      spec: { kind: 'alias', alias_id: a.alias_id },
      label: a.name,
      kindLabel: tr('Алиас', 'Alias'),
      hands: a.total_hands,
    });
    onClose();
  };

  const quickAliases = useMemo(() => {
    return [...aliases].sort((a, b) => {
      if (a.alias_id === activeAliasId) return -1;
      if (b.alias_id === activeAliasId) return 1;
      const ha = a.total_hands ?? 0;
      const hb = b.total_hands ?? 0;
      if (ha !== hb) return hb - ha;
      return a.name.localeCompare(b.name);
    });
  }, [aliases, activeAliasId]);

  useEffect(() => {
    if (!open) return;
    loadMoreAbortRef.current?.abort();
    setLoadingMore(false);
    setLoading(true);
    const ac = new AbortController();
    const id = window.setTimeout(() => {
      setOffset(0);
      api
        .listPlayers(
          {
            q: q.trim() || undefined,
            room: roomFilter || undefined,
            limit: PAGE_SIZE,
            offset: 0,
            sort: 'hands',
          },
          ac.signal
        )
        .then((res) => {
          if (ac.signal.aborted) return;
          setPlayers(res.players);
          setTotal(res.total);
        })
        .catch(() => {
          if (!ac.signal.aborted) {
            setPlayers([]);
            setTotal(0);
          }
        })
        .finally(() => {
          if (!ac.signal.aborted) setLoading(false);
        });
    }, q.trim() ? 150 : 0);
    return () => {
      window.clearTimeout(id);
      ac.abort();
      loadMoreAbortRef.current?.abort();
    };
  }, [open, dbKey, q, roomFilter]);

  const handleLoadMore = async () => {
    if (loadingMore || players.length >= total) return;
    loadMoreAbortRef.current?.abort();
    const ac = new AbortController();
    loadMoreAbortRef.current = ac;
    const nextOffset = offset + PAGE_SIZE;
    setLoadingMore(true);
    try {
      const res = await api.listPlayers(
        {
          q: q.trim() || undefined,
          room: roomFilter || undefined,
          limit: PAGE_SIZE,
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
      setTotal(res.total);
      setOffset(nextOffset);
    } catch {
      // ignore transient or aborted error
    } finally {
      if (!ac.signal.aborted) setLoadingMore(false);
    }
  };

  const roomSelectOptions = useMemo(
    () => [
      { value: '', label: tr('Все румы', 'All Rooms') },
      ...ALIAS_ROOM_OPTIONS,
    ],
    [tr]
  );

  return (
    <>
      <Modal
        open={open}
        onClose={onClose}
        size="wide"
        title={tr('Выбрать активный субъект анализа', 'Select Active Subject')}
        headerExtra={
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <button
              type="button"
              className="pd-btn sm"
              onClick={() => {
                setEditingAlias(null);
                setAliasEditorOpen(true);
              }}
            >
              <Plus size={13} />
              {tr('Создать алиас', 'New Alias')}
            </button>
            <button
              type="button"
              className="pd-btn sm gold"
              onClick={() => {
                onSelect({
                  spec: { kind: 'all' },
                  label: tr('Вся база (пул)', 'All Hands (Pool)'),
                  kindLabel: tr('Пул', 'Pool'),
                });
                onClose();
              }}
            >
              <Users size={13} />
              {tr('Вся база (пул)', 'All Hands (Pool)')}
            </button>
          </div>
        }
      >
        <div className="form-grid" style={{ minHeight: 420, alignContent: 'start' }}>
          {/* Quick-Access Saved Aliases Strip — 1 click to switch to any saved alias immediately! */}
          {aliases.length > 0 ? (
            <div className="alias-quick-bar">
              <span className="alias-quick-label">
                {tr('Алиасы:', 'Aliases:')}
              </span>
              <div className="alias-quick-pills">
                {quickAliases.slice(0, 8).map((a) => {
                  const isAct = a.alias_id === activeAliasId;
                  return (
                    <button
                      key={a.alias_id}
                      type="button"
                      className={`alias-quick-pill ${isAct ? 'active' : ''}`}
                      onClick={() => selectAlias(a)}
                      title={
                        a.members.length > 0
                          ? a.members
                              .slice(0, 6)
                              .map((m) => (m.room ? `${m.player_name} (${roomLabel(m.room)})` : m.player_name))
                              .join(', ')
                          : a.name
                      }
                    >
                      <span className="alias-quick-name">{a.name}</span>
                      {a.total_hands != null && a.total_hands > 0 ? (
                        <span className="alias-quick-hands num">{fmtInt(a.total_hands)}</span>
                      ) : null}
                    </button>
                  );
                })}
                {aliases.length > 8 ? (
                  <button
                    type="button"
                    className="alias-quick-pill more"
                    onClick={() => setTab('aliases')}
                  >
                    {tr(`Все ${aliases.length} →`, `All ${aliases.length} →`)}
                  </button>
                ) : null}
              </div>
            </div>
          ) : null}

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, alignItems: 'center' }}>
            <div className="pd-seg">
              <button
                type="button"
                aria-pressed={tab === 'players'}
                onClick={() => setTab('players')}
              >
                {tr('Игроки', 'Players')} ({fmtInt(total)})
              </button>
              <button
                type="button"
                aria-pressed={tab === 'aliases'}
                onClick={() => setTab('aliases')}
              >
                {tr('Алиасы', 'Aliases')} ({aliases.length})
              </button>
              <button
                type="button"
                aria-pressed={tab === 'cohorts'}
                onClick={() => setTab('cohorts')}
              >
                {tr('Когорты', 'Cohorts')} ({cohorts.length})
              </button>
            </div>

            {tab === 'players' ? (
              <>
                <div style={{ position: 'relative', flex: '1 1 200px', display: 'flex', alignItems: 'center' }}>
                  <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
                  <input
                    className="pd-input"
                    style={{ width: '100%', paddingLeft: 28 }}
                    value={q}
                    onChange={(e) => setQ(e.target.value)}
                    placeholder={tr('Поиск любого игрока по нику...', 'Search any player by nickname...')}
                    autoFocus
                  />
                </div>
                <PdSelect
                  size="sm"
                  ariaLabel={tr('Фильтр по руму', 'Filter by room')}
                  style={{ width: 150 }}
                  value={roomFilter}
                  options={roomSelectOptions}
                  onChange={setRoomFilter}
                />
              </>
            ) : null}
          </div>

          {tab === 'players' ? (
            <div className="pd-table-wrap" style={{ maxHeight: 400, border: '1px solid var(--line)', borderRadius: 10 }}>
              <table className="pd-table">
                <thead>
                  <tr>
                    <th>{tr('Игрок', 'Player')}</th>
                    <th>{tr('Рум', 'Room')}</th>
                    <th className="num">{tr('Рук', 'Hands')}</th>
                    <th className="num">VPIP / PFR</th>
                    <th className="num">bb/100</th>
                    <th className="num">EV bb/100</th>
                    {onDetachSubject ? <th style={{ width: 34 }} /> : null}
                  </tr>
                </thead>
                <tbody>
                  {players.map((p) => (
                    <tr
                      key={p.player_id}
                      className="clickable"
                      onClick={() => {
                        onSelect({
                          spec: { kind: 'player', player_id: p.player_id },
                          label: `${p.name} (${roomLabel(p.room)})`,
                          kindLabel: tr('Игрок', 'Player'),
                          hands: p.hands,
                        });
                        onClose();
                      }}
                    >
                      <td style={{ fontWeight: 650 }}>{p.name}</td>
                      <td className="dim">{roomLabel(p.room)}</td>
                      <td className="num">{fmtInt(p.hands)}</td>
                      <td className="num dim">
                        {fmtPct(p.vpip_pct, 0)} / {fmtPct(p.pfr_pct, 0)}
                      </td>
                      <td
                        className="num"
                        style={{
                          color:
                            p.bb_per_100 == null
                              ? 'var(--faint)'
                              : p.bb_per_100 >= 0
                                ? 'var(--hero)'
                                : 'var(--a-allin)',
                        }}
                      >
                        {fmtSigned(p.bb_per_100, 1)}
                      </td>
                      <td
                        className="num"
                        style={{
                          color:
                            p.ev_bb_per_100 == null
                              ? 'var(--faint)'
                              : p.ev_bb_per_100 >= 0
                                ? 'var(--hero)'
                                : 'var(--a-allin)',
                        }}
                      >
                        {fmtSigned(p.ev_bb_per_100, 1)}
                      </td>
                      {onDetachSubject ? (
                        <td style={{ textAlign: 'right', paddingRight: 6 }}>
                          <button
                            type="button"
                            className="pd-btn xs ghost icon-only"
                            title={tr('Открыть попап игрока в отдельном окне', 'Open player popup in separate window')}
                            aria-label={tr(`Открыть ${p.name} в новом окне`, `Pop out ${p.name}`)}
                            onClick={(e) => {
                              e.stopPropagation();
                              onDetachSubject({
                                spec: { kind: 'player', player_id: p.player_id },
                                label: `${p.name} (${roomLabel(p.room)})`,
                                kindLabel: tr('Игрок', 'Player'),
                                hands: p.hands,
                              });
                            }}
                          >
                            <ExternalLink size={12} />
                          </button>
                        </td>
                      ) : null}
                    </tr>
                  ))}
                  {loading ? (
                    <tr>
                      <td colSpan={onDetachSubject ? 7 : 6} className="dim" style={{ textAlign: 'center', padding: 20 }}>
                        {tr('Поиск игроков по базе…', 'Searching players…')}
                      </td>
                    </tr>
                  ) : players.length === 0 ? (
                    <tr>
                      <td colSpan={onDetachSubject ? 7 : 6} className="dim" style={{ textAlign: 'center', padding: 20 }}>
                        {tr('Игроки не найдены', 'No players found')}
                      </td>
                    </tr>
                  ) : players.length < total ? (
                    <tr>
                      <td colSpan={onDetachSubject ? 7 : 6} style={{ textAlign: 'center', padding: 8 }}>
                        <button
                          type="button"
                          className="pd-btn xs ghost"
                          disabled={loadingMore}
                          onClick={() => void handleLoadMore()}
                        >
                          {loadingMore
                            ? tr('Загрузка…', 'Loading…')
                            : tr(
                                `Показать ещё (показано ${fmtInt(players.length)} из ${fmtInt(total)})`,
                                `Load more (showing ${fmtInt(players.length)} of ${fmtInt(total)})`
                              )}
                        </button>
                      </td>
                    </tr>
                  ) : null}
                </tbody>
              </table>
            </div>
          ) : null}

          {tab === 'aliases' ? (
            <AliasListPane
              aliases={aliases}
              activeAliasId={activeAliasId}
              maxHeight={360}
              autoFocusSearch
              onSelectAlias={selectAlias}
              onEditAlias={(a) => {
                setEditingAlias(a);
                setAliasEditorOpen(true);
              }}
              onDetachAlias={
                onDetachSubject
                  ? (a) =>
                      onDetachSubject({
                        spec: { kind: 'alias', alias_id: a.alias_id },
                        label: a.name,
                        kindLabel: tr('Алиас', 'Alias'),
                        hands: a.total_hands,
                      })
                  : undefined
              }
              onCreateAlias={() => {
                setEditingAlias(null);
                setAliasEditorOpen(true);
              }}
              onOpenH2nImport={() => setH2nImportOpen(true)}
              onDeleted={onSubjectsChanged}
              onNotify={(tone, msg) => onNotify?.(tone, msg)}
            />
          ) : null}

          {tab === 'cohorts' ? (
            <div style={{ display: 'grid', gap: 6, maxHeight: 400, overflowY: 'auto' }}>
              {cohorts.map((c) => (
                <div
                  key={c.cohort_id}
                  style={{
                    display: 'grid',
                    gridTemplateColumns: onDetachSubject ? 'minmax(0, 1fr) auto' : 'minmax(0, 1fr)',
                    gap: 5,
                    alignItems: 'center',
                  }}
                >
                  <button
                    type="button"
                    className="hlist-row"
                    style={{ gridTemplateColumns: 'minmax(0, 1fr) auto' }}
                    onClick={() => {
                      onSelect({
                        spec: { kind: 'cohort', cohort_id: c.cohort_id },
                        label: c.name,
                        kindLabel: tr('Когорта', 'Cohort'),
                      });
                      onClose();
                    }}
                  >
                    <div className="hlist-meta">
                      <b>{c.name}</b>
                      <small>
                        {c.mode === 'dynamic' ? tr('Динамическая', 'Dynamic') : tr('Вручную', 'Manual')} · {fmtInt(c.member_count)} {tr('игроков', 'players')}
                      </small>
                    </div>
                    <span className="pd-badge gold">{tr('Выбрать', 'Select')}</span>
                  </button>
                  {onDetachSubject ? (
                    <button
                      type="button"
                      className="pd-btn sm ghost icon-only"
                      title={tr('Открыть попап когорты в отдельном окне', 'Open cohort popup in separate window')}
                      aria-label={tr(`Открыть ${c.name} в новом окне`, `Pop out ${c.name}`)}
                      onClick={() =>
                        onDetachSubject({
                          spec: { kind: 'cohort', cohort_id: c.cohort_id },
                          label: c.name,
                          kindLabel: tr('Когорта', 'Cohort'),
                        })
                      }
                    >
                      <ExternalLink size={13} />
                    </button>
                  ) : null}
                </div>
              ))}
              {cohorts.length === 0 ? (
                <div className="pd-empty">
                  {tr(
                    'Когорт пока нет. Создайте их во вкладке «Базы».',
                    'No cohorts yet. Create one in Databases.'
                  )}
                </div>
              ) : null}
            </div>
          ) : null}
        </div>
      </Modal>

      <H2nAliasImportModal
        open={h2nImportOpen}
        onClose={() => setH2nImportOpen(false)}
        h2nConfigPath={h2nConfigPath}
        onChangeH2nConfigPath={onChangeH2nConfigPath}
        onImported={async () => {
          await onSubjectsChanged?.();
          setTab('aliases');
        }}
        onNotify={(tone, msg) => onNotify?.(tone, msg)}
      />

      <AliasEditorModal
        open={aliasEditorOpen}
        onClose={() => setAliasEditorOpen(false)}
        dbKey={dbKey}
        editingAlias={editingAlias}
        allowSelectOnSave
        selectButtonLabel={tr('Сохранить и выбрать', 'Save & Select')}
        onNotify={onNotify}
        onSaved={async (saved, selectImmediately) => {
          await onSubjectsChanged?.();
          if (selectImmediately) {
            onSelect({
              spec: { kind: 'alias', alias_id: saved.alias_id },
              label: saved.name,
              kindLabel: tr('Алиас', 'Alias'),
              hands: saved.total_hands,
            });
            onClose();
          } else {
            setTab('aliases');
          }
        }}
      />
    </>
  );
};
