import React, { useEffect, useMemo, useRef, useState } from 'react';
import { FolderDown, Pencil, Plus, Search, Trash2, Users } from 'lucide-react';
import { api } from '../api/client';
import type { AliasDto, CohortDto, PlayerDto, SubjectSpec } from '../api/types';
import { useI18n } from '../i18n';
import { cleanPath, fmtInt, fmtPct, fmtSigned, roomLabel } from '../utils/format';
import { ALIAS_ROOM_OPTIONS, AliasEditorModal } from './AliasEditorModal';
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
  onSubjectsChanged,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [tab, setTab] = useState<'players' | 'aliases' | 'cohorts'>('players');
  const [q, setQ] = useState('');
  const [aliasQ, setAliasQ] = useState('');
  const [roomFilter, setRoomFilter] = useState('');
  const [players, setPlayers] = useState<PlayerDto[]>([]);
  const [total, setTotal] = useState(0);
  const [offset, setOffset] = useState(0);
  const [loading, setLoading] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [importingH2n, setImportingH2n] = useState(false);
  const loadMoreAbortRef = useRef<AbortController | null>(null);

  // Built-in multi-room Alias Creator / Editor right inside the Subject Picker
  const [aliasEditorOpen, setAliasEditorOpen] = useState(false);
  const [editingAlias, setEditingAlias] = useState<AliasDto | null>(null);

  const activeAliasId = activeSubject?.spec.kind === 'alias' ? activeSubject.spec.alias_id : null;

  // Reset search & smart initial tab on fresh open or DB switch
  useEffect(() => {
    if (open) {
      setQ('');
      setAliasQ('');
      setRoomFilter('');
      setOffset(0);
      setTab(activeAliasId != null ? 'aliases' : 'players');
      setLoading(true);
    }
  }, [open, dbKey, activeAliasId]);

  const selectAlias = (a: AliasDto) => {
    onSelect({
      spec: { kind: 'alias', alias_id: a.alias_id },
      label: a.name,
      kindLabel: 'Алиас',
      hands: a.total_hands,
    });
    onClose();
  };

  const handleDeleteAlias = async (a: AliasDto) => {
    const ok = window.confirm(
      tr(
        `Удалить глобальный алиас «${a.name}»? Он исчезнет из всех баз.`,
        `Delete global alias "${a.name}"? It will be removed from all databases.`
      )
    );
    if (!ok) return;
    try {
      await api.deleteAlias(a.alias_id);
      onNotify?.('info', tr(`Алиас «${a.name}» удалён`, `Alias "${a.name}" deleted`));
      await onSubjectsChanged?.();
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка удаления алиаса', 'Failed to delete alias')
      );
    }
  };

  const handleImportH2nAliases = async () => {
    let targetPath = h2nConfigPath.trim();
    if (!targetPath) {
      try {
        const picked = await api.pickFolder({
          title: tr('Выберите папку Hand2Note 3 Config (с .alias)', 'Select Hand2Note 3 Config Folder (.alias)'),
        });
        if (picked.cancelled || !picked.path) return;
        targetPath = cleanPath(picked.path);
        onChangeH2nConfigPath?.(targetPath);
      } catch (err: unknown) {
        onNotify?.(
          'bad',
          err instanceof Error ? err.message : tr('Не удалось выбрать папку H2N3 Config', 'Failed to select H2N3 Config folder')
        );
        return;
      }
    }
    setImportingH2n(true);
    try {
      const res = await api.importH2nAliases(targetPath, []);
      await onSubjectsChanged?.();
      setTab('aliases');
      onNotify?.(
        res.imported > 0 ? 'good' : 'info',
        res.imported > 0
          ? tr(
              `Импортировано алиасов H2N3: ${res.imported} (${res.total_member_links} связей) — сохранены для всех баз`,
              `Imported ${res.imported} H2N3 aliases (${res.total_member_links} links) — saved globally`
            )
          : tr(
              'В указанной папке H2N3 Config не найдено файлов .alias',
              'No .alias files found in the selected H2N3 Config folder'
            )
      );
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка импорта алиасов H2N3', 'Failed to import H2N3 aliases')
      );
    } finally {
      setImportingH2n(false);
    }
  };

  const filteredAliases = useMemo(() => {
    const needle = aliasQ.trim().toLowerCase();
    const list = !needle
      ? [...aliases]
      : aliases.filter((a) => {
          if (a.name.toLowerCase().includes(needle)) return true;
          return a.members.some(
            (m) =>
              (m.player_name && m.player_name.toLowerCase().includes(needle)) ||
              (m.room && m.room.toLowerCase().includes(needle))
          );
        });
    return list.sort((a, b) => {
      const ha = a.total_hands ?? 0;
      const hb = b.total_hands ?? 0;
      if (ha !== hb) return hb - ha;
      const ma = a.matched_members ?? 0;
      const mb = b.matched_members ?? 0;
      if (ma !== mb) return mb - ma;
      return a.name.localeCompare(b.name);
    });
  }, [aliases, aliasQ]);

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
            ) : tab === 'aliases' ? (
              <>
                <div style={{ position: 'relative', flex: '1 1 180px', display: 'flex', alignItems: 'center' }}>
                  <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
                  <input
                    className="pd-input"
                    style={{ width: '100%', paddingLeft: 28 }}
                    value={aliasQ}
                    onChange={(e) => setAliasQ(e.target.value)}
                    placeholder={tr('Поиск алиасов по названию или нику…', 'Filter aliases by name or nick…')}
                    autoFocus
                  />
                </div>
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={importingH2n}
                  onClick={() => void handleImportH2nAliases()}
                  title={
                    h2nConfigPath.trim()
                      ? tr(`Импортировать .alias из ${h2nConfigPath}`, `Import .alias from ${h2nConfigPath}`)
                      : tr('Выбрать папку Hand2Note 3 Config и импортировать .alias', 'Select Hand2Note 3 Config folder & import .alias')
                  }
                >
                  <FolderDown size={13} />
                  {importingH2n ? tr('Импорт…', 'Importing…') : tr('Импорт H2N3', 'Import H2N3')}
                </button>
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
                          kindLabel: 'Игрок',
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
                    </tr>
                  ))}
                  {loading ? (
                    <tr>
                      <td colSpan={6} className="dim" style={{ textAlign: 'center', padding: 20 }}>
                        {tr('Поиск игроков по базе…', 'Searching players…')}
                      </td>
                    </tr>
                  ) : players.length === 0 ? (
                    <tr>
                      <td colSpan={6} className="dim" style={{ textAlign: 'center', padding: 20 }}>
                        {tr('Игроки не найдены', 'No players found')}
                      </td>
                    </tr>
                  ) : players.length < total ? (
                    <tr>
                      <td colSpan={6} style={{ textAlign: 'center', padding: 8 }}>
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
            <div style={{ display: 'grid', gap: 6, maxHeight: 400, overflowY: 'auto' }}>
              {filteredAliases.map((a) => {
                const isAct = a.alias_id === activeAliasId;
                const matched = a.matched_members ?? a.members.filter((m) => m.player_id != null).length;
                const totalH = a.total_hands ?? 0;
                return (
                  <div
                    key={a.alias_id}
                    style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) auto auto', gap: 5, alignItems: 'center' }}
                  >
                    <button
                      type="button"
                      className={`hlist-row ${isAct ? 'active' : ''}`}
                      style={{
                        gridTemplateColumns: 'minmax(0, 1fr) auto',
                        borderColor: isAct ? 'var(--accent-border)' : undefined,
                        background: isAct ? 'var(--accent-bg)' : undefined,
                      }}
                      onClick={() => selectAlias(a)}
                    >
                      <div className="hlist-meta">
                        <div style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                          <b>{a.name}</b>
                          <span className="faint num" style={{ fontSize: 11.5 }}>
                            {totalH > 0
                              ? tr(
                                  `${matched}/${a.members.length} в базе · ${fmtInt(totalH)} рук`,
                                  `${matched}/${a.members.length} in DB · ${fmtInt(totalH)} hands`
                                )
                              : tr(
                                  `${a.members.length} ник. · 0 рук в этой базе`,
                                  `${a.members.length} nicks · 0 hands in this DB`
                                )}
                          </span>
                        </div>
                        <small>
                          {a.members
                            .slice(0, 6)
                            .map((m) => (m.room ? `${m.player_name} (${roomLabel(m.room)})` : m.player_name))
                            .join(', ')}
                          {a.members.length > 6 ? ` +${a.members.length - 6}` : ''}
                        </small>
                      </div>
                      <span className={`pd-badge ${isAct ? 'green' : 'gold'}`}>
                        {isAct ? tr('Активен', 'Active') : tr('Выбрать', 'Select')}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="pd-btn sm ghost icon-only"
                      title={tr('Редактировать состав алиаса', 'Edit alias members')}
                      aria-label={tr(`Редактировать ${a.name}`, `Edit ${a.name}`)}
                      onClick={() => {
                        setEditingAlias(a);
                        setAliasEditorOpen(true);
                      }}
                    >
                      <Pencil size={13} />
                    </button>
                    <button
                      type="button"
                      className="pd-btn sm ghost-danger icon-only"
                      title={tr('Удалить алиас', 'Delete alias')}
                      aria-label={tr(`Удалить ${a.name}`, `Delete ${a.name}`)}
                      onClick={() => void handleDeleteAlias(a)}
                    >
                      <Trash2 size={13} />
                    </button>
                  </div>
                );
              })}
              {aliases.length > 0 && filteredAliases.length === 0 ? (
                <div className="pd-empty">
                  {tr('По этому запросу алиасов не найдено.', 'No aliases match your search.')}
                </div>
              ) : null}
              {aliases.length === 0 ? (
                <div className="pd-empty" style={{ display: 'grid', gap: 10, justifyItems: 'center' }}>
                  <span>
                    {tr(
                      'Алиасов пока нет — объедините свои ники с разных румов, аккаунты учеников или группу регов. Алиасы сохраняются глобально для всех баз.',
                      'No aliases yet — combine your accounts across rooms, student profiles, or reg groups. Aliases are saved globally across all databases.'
                    )}
                  </span>
                  <div style={{ display: 'inline-flex', gap: 8, flexWrap: 'wrap', justifyContent: 'center' }}>
                    <button
                      type="button"
                      className="pd-btn sm gold"
                      onClick={() => {
                        setEditingAlias(null);
                        setAliasEditorOpen(true);
                      }}
                    >
                      <Plus size={13} />
                      {tr('Создать первый алиас', 'Create First Alias')}
                    </button>
                    <button
                      type="button"
                      className="pd-btn sm"
                      disabled={importingH2n}
                      onClick={() => void handleImportH2nAliases()}
                    >
                      <FolderDown size={13} />
                      {tr('Импортировать из H2N3', 'Import from H2N3')}
                    </button>
                  </div>
                </div>
              ) : null}
            </div>
          ) : null}

          {tab === 'cohorts' ? (
            <div style={{ display: 'grid', gap: 6, maxHeight: 400, overflowY: 'auto' }}>
              {cohorts.map((c) => (
                <button
                  key={c.cohort_id}
                  type="button"
                  className="hlist-row"
                  style={{ gridTemplateColumns: 'minmax(0, 1fr) auto' }}
                  onClick={() => {
                    onSelect({
                      spec: { kind: 'cohort', cohort_id: c.cohort_id },
                      label: c.name,
                      kindLabel: 'Когорта',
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
              ))}
              {cohorts.length === 0 ? (
                <div className="pd-empty">
                  {tr(
                    'Когорт нет — создайте динамическую когорту в разделе «Базы».',
                    'No cohorts yet — create a dynamic cohort in the Databases tab.'
                  )}
                </div>
              ) : null}
            </div>
          ) : null}
        </div>
      </Modal>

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
              kindLabel: 'Алиас',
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
