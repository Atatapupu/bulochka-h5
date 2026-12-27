import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Check, ChevronDown, ChevronRight, Plus, Search, Users, X } from 'lucide-react';
import { api } from '../api/client';
import type { AliasDto, AliasMemberDto, PlayerDto } from '../api/types';
import { useI18n } from '../i18n';
import { fmtInt, fmtPct, roomLabel } from '../utils/format';
import { dateStrToUtcEnd, dateStrToUtcStart } from '../utils/uiPrefs';
import { Modal } from './Modal';
import { PdSelect } from './PdSelect';

export const ALIAS_ROOM_OPTIONS = [
  { value: 'wpn', label: 'WPN' },
  { value: 'ggpoker', label: 'GGPoker' },
  { value: 'pokerstars', label: 'PokerStars' },
  { value: 'coinpoker', label: 'CoinPoker' },
  { value: 'chico', label: 'Chico' },
  { value: '888poker', label: '888poker' },
  { value: 'winamax', label: 'Winamax' },
  { value: 'ipoker', label: 'iPoker' },
  { value: 'clubgg', label: 'ClubGG' },
  { value: 'wpt', label: 'WPT Global' },
  { value: 'suprema', label: 'Suprema' },
  { value: 'clawpoker', label: 'ClawPoker' },
  { value: 'partypoker', label: 'PartyPoker' },
  { value: 'pppoker', label: 'PPPoker' },
  { value: 'pokerdom', label: 'Pokerdom' },
  { value: 'xpoker', label: 'XPoker' },
  { value: 'vbet', label: 'VBet' },
  { value: 'autopilotpoker', label: 'AutopilotPoker' },
];

interface DraftMember {
  key: string;
  player_id?: number | null;
  room: string;
  player_name: string;
  hands?: number | null;
  min_timestamp_utc?: number | null;
  max_timestamp_utc?: number | null;
}

function memberKey(room: string, name: string, playerId?: number | null): string {
  if (playerId != null && playerId > 0) return `id:${playerId}`;
  return `rn:${(room || '').toLowerCase()}:${(name || '').trim().toLowerCase()}`;
}

function toLocalDateStr(ts?: number | null): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

interface AliasEditorModalProps {
  open: boolean;
  onClose: () => void;
  dbKey: string;
  dbIdentity?: string;
  editingAlias?: AliasDto | null;
  existingFolders?: string[];
  allowSelectOnSave?: boolean;
  selectButtonLabel?: string;
  onSaved: (saved: AliasDto, selectImmediately: boolean) => void | Promise<void>;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

const PAGE_SIZE = 60;

export const AliasEditorModal: React.FC<AliasEditorModalProps> = ({
  open,
  onClose,
  dbKey,
  dbIdentity,
  editingAlias = null,
  existingFolders = [],
  allowSelectOnSave = false,
  selectButtonLabel,
  onSaved,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [name, setName] = useState('');
  const [folder, setFolder] = useState('');
  const [members, setMembers] = useState<DraftMember[]>([]);
  const [minDate, setMinDate] = useState('');
  const [maxDate, setMaxDate] = useState('');
  const [showDates, setShowDates] = useState(false);

  // Live server-side player search across ALL players in active DB
  const [searchQ, setSearchQ] = useState('');
  const [memberQuery, setMemberQuery] = useState('');
  const [roomFilter, setRoomFilter] = useState('');
  const [players, setPlayers] = useState<PlayerDto[]>([]);
  const [totalPlayers, setTotalPlayers] = useState(0);
  const [offset, setOffset] = useState(0);
  const [loadingPlayers, setLoadingPlayers] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);

  // Optional manual bulk paste drawer (supports mixing rooms seamlessly)
  const [manualOpen, setManualOpen] = useState(false);
  const [manualRoom, setManualRoom] = useState('wpn');
  const [manualText, setManualText] = useState('');

  const effectiveDbKey = dbIdentity ?? dbKey;
  const [saving, setSaving] = useState(false);
  const [discardConfirmOpen, setDiscardConfirmOpen] = useState(false);
  const initialSigRef = useRef<string>('');
  const initialDatesRef = useRef<{ min: string; max: string }>({ min: '', max: '' });
  const datesEditedRef = useRef<boolean>(false);
  const membersRef = useRef<DraftMember[]>([]);
  membersRef.current = members;

  const applyMembersChange = (updater: (prev: DraftMember[]) => DraftMember[]) => {
    const next = updater(membersRef.current);
    membersRef.current = next;
    setMembers(next);
    if (!datesEditedRef.current) {
      let nextMin = '';
      let nextMax = '';
      if (next.length > 0) {
        const sigs = new Set(
          next.map((m) => `${toLocalDateStr(m.min_timestamp_utc)}|${toLocalDateStr(m.max_timestamp_utc)}`)
        );
        if (sigs.size === 1) {
          nextMin = toLocalDateStr(next[0].min_timestamp_utc);
          nextMax = toLocalDateStr(next[0].max_timestamp_utc);
        }
      }
      setMinDate(nextMin);
      setMaxDate(nextMax);
      initialDatesRef.current = { min: nextMin, max: nextMax };
    }
  };

  const buildDraftSig = (nm: string, fl: string, ms: DraftMember[], d1: string, d2: string) =>
    `${nm.trim()}|${fl.trim()}|${d1}|${d2}|${ms.map((m) => `${m.room.toLowerCase()}:${m.player_name.toLowerCase()}`).sort().join(',')}`;

  // Initialize form whenever modal opens or target alias changes
  useEffect(() => {
    if (!open) return;
    setSearchQ('');
    setMemberQuery('');
    setRoomFilter('');
    setOffset(0);
    setManualOpen(false);
    setManualText('');
    setDiscardConfirmOpen(false);

    if (editingAlias) {
      const initFolder = (editingAlias.folder ?? '').trim();
      setName(editingAlias.name);
      setFolder(initFolder);
      const mapped: DraftMember[] = editingAlias.members
        .filter((m) => (m.player_name && m.player_name.trim()) || m.player_id != null)
        .map((m) => {
          const r = (m.room || 'unknown').toLowerCase();
          const pn = (m.player_name || `#${m.player_id ?? ''}`).trim();
          return {
            key: memberKey(r, pn, m.player_id),
            player_id: m.player_id ?? null,
            room: r,
            player_name: pn,
            hands: m.hands ?? null,
            min_timestamp_utc: m.min_timestamp_utc ?? null,
            max_timestamp_utc: m.max_timestamp_utc ?? null,
          };
        });
      membersRef.current = mapped;
      setMembers(mapped);
      const firstMin = editingAlias.members.find((m) => m.min_timestamp_utc)?.min_timestamp_utc;
      const firstMax = editingAlias.members.find((m) => m.max_timestamp_utc)?.max_timestamp_utc;
      const d1 = toLocalDateStr(firstMin);
      const d2 = toLocalDateStr(firstMax);
      setMinDate(d1);
      setMaxDate(d2);
      setShowDates(Boolean(firstMin || firstMax));
      datesEditedRef.current = false;
      initialDatesRef.current = { min: d1, max: d2 };
      initialSigRef.current = buildDraftSig(editingAlias.name, initFolder, mapped, d1, d2);
    } else {
      setName('');
      setFolder('');
      setMembers([]);
      setMinDate('');
      setMaxDate('');
      setShowDates(false);
      membersRef.current = [];
      datesEditedRef.current = false;
      initialDatesRef.current = { min: '', max: '' };
      initialSigRef.current = buildDraftSig('', '', [], '', '');
    }
  }, [open, editingAlias, effectiveDbKey]);

  // Debounced live server search across the entire database
  useEffect(() => {
    if (!open) return;
    const ac = new AbortController();
    const id = window.setTimeout(() => {
      setLoadingPlayers(true);
      setOffset(0);
      api
        .listPlayers(
          {
            q: searchQ.trim() || undefined,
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
          setTotalPlayers(res.total);
        })
        .catch(() => {
          if (!ac.signal.aborted) {
            setPlayers([]);
            setTotalPlayers(0);
          }
        })
        .finally(() => {
          if (!ac.signal.aborted) setLoadingPlayers(false);
        });
    }, 150);
    return () => {
      window.clearTimeout(id);
      ac.abort();
      loadMoreAbortRef.current?.abort();
    };
  }, [open, effectiveDbKey, searchQ, roomFilter]);

  const loadMoreAbortRef = useRef<AbortController | null>(null);

  const handleLoadMore = async () => {
    if (loadingMore || players.length >= totalPlayers) return;
    loadMoreAbortRef.current?.abort();
    const ac = new AbortController();
    loadMoreAbortRef.current = ac;
    const nextOffset = offset + PAGE_SIZE;
    setLoadingMore(true);
    try {
      const res = await api.listPlayers(
        {
          q: searchQ.trim() || undefined,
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
      setTotalPlayers(res.total);
      setOffset(nextOffset);
    } catch {
      // ignore transient or aborted error
    } finally {
      if (!ac.signal.aborted) setLoadingMore(false);
    }
  };

  const memberKeys = useMemo(() => new Set(members.map((m) => m.key)), [members]);
  const memberNameRoomKeys = useMemo(
    () => new Set(members.map((m) => `rn:${m.room.toLowerCase()}:${m.player_name.toLowerCase()}`)),
    [members]
  );

  const isPlayerSelected = (p: PlayerDto): boolean => {
    return (
      memberKeys.has(`id:${p.player_id}`) ||
      memberNameRoomKeys.has(`rn:${p.room.toLowerCase()}:${p.name.trim().toLowerCase()}`)
    );
  };

  const togglePlayer = (p: PlayerDto) => {
    const idKey = `id:${p.player_id}`;
    const rnKey = `rn:${p.room.toLowerCase()}:${p.name.trim().toLowerCase()}`;
    if (isPlayerSelected(p)) {
      applyMembersChange((prev) =>
        prev.filter(
          (m) =>
            m.key !== idKey &&
            `rn:${m.room.toLowerCase()}:${m.player_name.toLowerCase()}` !== rnKey
        )
      );
    } else {
      applyMembersChange((prev) => [
        ...prev,
        {
          key: idKey,
          player_id: p.player_id,
          room: p.room,
          player_name: p.name,
          hands: p.hands,
        },
      ]);
    }
  };

  const handleAddManualNicks = () => {
    const names = manualText
      .split(/[\n,;]+/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (names.length === 0) return;
    applyMembersChange((prev) => {
      const next = [...prev];
      const existingRn = new Set(
        prev.map((m) => `rn:${m.room.toLowerCase()}:${m.player_name.toLowerCase()}`)
      );
      for (const pn of names) {
        const rnKey = `rn:${manualRoom.toLowerCase()}:${pn.toLowerCase()}`;
        if (!existingRn.has(rnKey)) {
          existingRn.add(rnKey);
          next.push({
            key: rnKey,
            room: manualRoom,
            player_name: pn,
          });
        }
      }
      return next;
    });
    setManualText('');
  };

  const handleSave = async (selectImmediately: boolean) => {
    const trimmed = name.trim();
    if (!trimmed || members.length === 0 || saving) return;
    setSaving(true);
    const minTs = minDate ? dateStrToUtcStart(minDate) : null;
    const maxTs = maxDate ? dateStrToUtcEnd(maxDate) : null;
    const minChanged = minDate !== initialDatesRef.current.min;
    const maxChanged = maxDate !== initialDatesRef.current.max;

    const payloadMembers: AliasMemberDto[] = members.map((m) => ({
      player_id: m.player_id ?? undefined,
      room: m.room,
      player_name: m.player_name,
      min_timestamp_utc: minChanged ? minTs : (m.min_timestamp_utc ?? null),
      max_timestamp_utc: maxChanged ? maxTs : (m.max_timestamp_utc ?? null),
    }));

    try {
      const saved = await api.saveAlias({
        alias_id: editingAlias?.alias_id,
        name: trimmed,
        folder: folder.trim(),
        members: payloadMembers,
      });
      onNotify?.(
        'good',
        editingAlias
          ? tr(`Алиас «${saved.name}» обновлён (${saved.members.length} ник.)`, `Alias "${saved.name}" updated (${saved.members.length} nicks)`)
          : tr(`Алиас «${saved.name}» создан (${saved.members.length} ник.)`, `Alias "${saved.name}" created (${saved.members.length} nicks)`)
      );
      await onSaved(saved, selectImmediately);
      onClose();
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось сохранить алиас', 'Failed to save alias')
      );
    } finally {
      setSaving(false);
    }
  };

  const roomSelectOptions = useMemo(
    () => [
      { value: '', label: tr('Все румы', 'All Rooms') },
      ...ALIAS_ROOM_OPTIONS,
    ],
    [tr]
  );

  const isDirty = useMemo(
    () => buildDraftSig(name, folder, members, minDate, maxDate) !== initialSigRef.current,
    [name, folder, members, minDate, maxDate]
  );

  const selectedHandsSum = useMemo(
    () => members.reduce((sum, m) => sum + (m.hands ?? 0), 0),
    [members]
  );

  const hasMixedDates = useMemo(() => {
    if (members.length <= 1) return false;
    const sigs = new Set(
      members.map((m) => `${m.min_timestamp_utc ?? ''}:${m.max_timestamp_utc ?? ''}`)
    );
    return sigs.size > 1;
  }, [members]);

  const visibleMembers = useMemo(() => {
    const q = memberQuery.trim().toLowerCase();
    if (!q) return members;
    return members.filter(
      (m) =>
        m.player_name.toLowerCase().includes(q) ||
        roomLabel(m.room).toLowerCase().includes(q)
    );
  }, [members, memberQuery]);

  const attemptClose = () => {
    if (saving) return;
    if (isDirty && (Boolean(editingAlias) || members.length > 0)) {
      setDiscardConfirmOpen(true);
      return;
    }
    onClose();
  };

  return (
    <Modal
      open={open}
      onClose={attemptClose}
      size="wide"
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0, maxWidth: '100%' }}>
          <Users size={16} style={{ color: 'var(--accent)', flex: 'none' }} />
          <span
            style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', minWidth: 0 }}
            title={editingAlias ? editingAlias.name : undefined}
          >
            {editingAlias
              ? tr(`Редактировать алиас «${editingAlias.name}»`, `Edit Alias "${editingAlias.name}"`)
              : tr('Создать мультирумный алиас', 'Create Multi-Room Alias')}
          </span>
        </span>
      }
      footer={
        <>
          <button
            type="button"
            className="pd-btn sm"
            style={{ marginLeft: 'auto' }}
            disabled={saving}
            onClick={attemptClose}
          >
            {tr('Отмена', 'Cancel')}
          </button>
          {allowSelectOnSave ? (
            <>
              <button
                type="button"
                className="pd-btn sm"
                disabled={saving || !name.trim() || members.length === 0}
                title={
                  !name.trim()
                    ? tr('Введите название алиаса', 'Enter alias name')
                    : members.length === 0
                      ? tr('Добавьте хотя бы одного игрока', 'Add at least one player')
                      : undefined
                }
                onClick={() => void handleSave(false)}
              >
                {tr('Сохранить', 'Save')}
              </button>
              <button
                type="button"
                className="pd-btn sm gold"
                disabled={saving || !name.trim() || members.length === 0}
                title={
                  !name.trim()
                    ? tr('Введите название алиаса', 'Enter alias name')
                    : members.length === 0
                      ? tr('Добавьте хотя бы одного игрока', 'Add at least one player')
                      : undefined
                }
                onClick={() => void handleSave(true)}
              >
                <Check size={13} />
                {saving
                  ? tr('Сохранение…', 'Saving…')
                  : selectButtonLabel || tr('Создать и выбрать', 'Create & Select')}
              </button>
            </>
          ) : (
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={saving || !name.trim() || members.length === 0}
              onClick={() => void handleSave(false)}
            >
              <Check size={13} />
              {saving ? tr('Сохранение…', 'Saving…') : tr('Сохранить алиас', 'Save Alias')}
            </button>
          )}
        </>
      }
    >
      <div className="form-grid" style={{ gap: 10 }}>
        {/* Row 1: Alias name + optional Group + optional date toggle */}
        <div
          style={{
            display: 'grid',
            gridTemplateColumns: 'minmax(0, 1.3fr) minmax(130px, 0.9fr) auto',
            gap: 8,
            alignItems: 'end',
          }}
        >
          <div className="form-row" style={{ margin: 0 }}>
            <label>{tr('Название алиаса', 'Alias name')}</label>
            <input
              className="pd-input"
              value={name}
              onChange={(e) => setName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && name.trim() && members.length > 0 && !saving) {
                  e.preventDefault();
                  void handleSave(allowSelectOnSave);
                }
              }}
              placeholder={tr('Напр. Мои аккаунты / Ученик Иван / Топ-реги', 'e.g. My Accounts / Student Alex / Pool Regs')}
              autoFocus
            />
          </div>
          <div className="form-row" style={{ margin: 0 }}>
            <label>{tr('Группа (необяз.)', 'Group (optional)')}</label>
            <input
              className="pd-input"
              list="alias-editor-folder-opts"
              value={folder}
              onChange={(e) => setFolder(e.target.value)}
              placeholder={tr('Напр. PS10 GROUP', 'e.g. PS10 GROUP')}
            />
            <datalist id="alias-editor-folder-opts">
              {existingFolders.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </div>
          <button
            type="button"
            className={`pd-btn sm ${showDates ? 'active' : 'ghost'}`}
            onClick={() => setShowDates((v) => !v)}
          >
            {tr('Период дат', 'Date Range')}
          </button>
        </div>

        {showDates ? (
          <div style={{ display: 'grid', gap: 6 }}>
            <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
              <div className="form-row" style={{ margin: 0 }}>
                <label>{tr('Дата от', 'Date from')}</label>
                <input
                  className="pd-input"
                  type="date"
                  value={minDate}
                  onChange={(e) => {
                    datesEditedRef.current = true;
                    setMinDate(e.target.value);
                  }}
                />
              </div>
              <div className="form-row" style={{ margin: 0 }}>
                <label>{tr('Дата до', 'Date to')}</label>
                <input
                  className="pd-input"
                  type="date"
                  value={maxDate}
                  onChange={(e) => {
                    datesEditedRef.current = true;
                    setMaxDate(e.target.value);
                  }}
                />
              </div>
            </div>
            {hasMixedDates ? (
              <div className="faint" style={{ fontSize: 11.5 }}>
                {tr(
                  'У участников заданы разные даты; изменение поля «Дата от»/«Дата до» применится ко всем участникам алиаса.',
                  'Members currently have different date bounds; editing From/To here will apply to all members.'
                )}
              </div>
            ) : null}
          </div>
        ) : null}

        {/* Selected Members Chips */}
        <div className="alias-chips-box">
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
            <span style={{ fontSize: 11.5, fontWeight: 650, color: 'var(--dim)' }}>
              {tr('Игроки в алиасе', 'Alias Members')} ({members.length}
              {selectedHandsSum > 0 ? ` · ${fmtInt(selectedHandsSum)} ${tr('рук', 'hands')}` : ''})
              {memberQuery.trim() ? ` · ${tr(`показано ${visibleMembers.length}`, `shown ${visibleMembers.length}`)}` : ''}
            </span>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              {members.length > 8 || memberQuery.trim() ? (
                <div style={{ position: 'relative', display: 'inline-flex', alignItems: 'center' }}>
                  <Search size={11} style={{ position: 'absolute', left: 7, color: 'var(--faint)', pointerEvents: 'none' }} />
                  <input
                    className="pd-input xs"
                    data-testid="alias-member-filter"
                    style={{ width: 170, paddingLeft: 23, height: 24, fontSize: 11.5 }}
                    value={memberQuery}
                    onChange={(e) => setMemberQuery(e.target.value)}
                    placeholder={tr('Фильтр участников…', 'Filter members…')}
                  />
                </div>
              ) : null}
              {members.length > 0 ? (
                <button
                  type="button"
                  className="pd-btn xs ghost"
                  style={{ color: 'var(--dim)' }}
                  onClick={() => {
                    applyMembersChange(() => []);
                    setMemberQuery('');
                  }}
                >
                  {tr('Очистить', 'Clear')}
                </button>
              ) : null}
            </div>
          </div>
          {members.length === 0 ? (
            <div className="faint" style={{ fontSize: 12 }}>
              {tr('Выберите ники ниже.', 'Select nicknames below.')}
            </div>
          ) : visibleMembers.length === 0 ? (
            <div className="faint" style={{ fontSize: 12 }}>
              {tr('Никто из участников не подходит под фильтр.', 'No alias members match filter.')}
            </div>
          ) : (
            <div className="alias-chips-list">
              {visibleMembers.map((m) => (
                <span key={m.key} className="alias-chip">
                  <b>{m.player_name}</b>
                  <small>
                    {roomLabel(m.room)}
                    {m.hands != null && m.hands > 0 ? ` · ${fmtInt(m.hands)}` : ''}
                  </small>
                  <button
                    type="button"
                    aria-label={tr(`Убрать ${m.player_name}`, `Remove ${m.player_name}`)}
                    onClick={() => applyMembersChange((prev) => prev.filter((x) => x.key !== m.key))}
                  >
                    <X size={11} />
                  </button>
                </span>
              ))}
            </div>
          )}
        </div>

        {/* Live Full-Database Search + Room Filter */}
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, alignItems: 'center' }}>
          <div style={{ position: 'relative', flex: '1 1 220px', display: 'flex', alignItems: 'center' }}>
            <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
            <input
              className="pd-input"
              style={{ width: '100%', paddingLeft: 28 }}
              value={searchQ}
              onChange={(e) => setSearchQ(e.target.value)}
              placeholder={tr('Поиск по всей базе по нику...', 'Search all players by nickname...')}
            />
          </div>
          <PdSelect
            size="sm"
            ariaLabel={tr('Фильтр по руму', 'Filter by room')}
            style={{ width: 155 }}
            value={roomFilter}
            options={roomSelectOptions}
            onChange={setRoomFilter}
          />
          <span className="faint num" style={{ fontSize: 11.5 }}>
            {tr('Найдено:', 'Found:')} {fmtInt(totalPlayers)}
          </span>
        </div>

        {/* Live Search Results Table */}
        <div className="pd-table-wrap" style={{ maxHeight: 270, border: '1px solid var(--line)', borderRadius: 9 }}>
          <table className="pd-table">
            <thead>
              <tr>
                <th>{tr('Игрок', 'Player')}</th>
                <th>{tr('Рум', 'Room')}</th>
                <th className="num">{tr('Рук', 'Hands')}</th>
                <th className="num">VPIP / PFR</th>
                <th style={{ width: 92 }} />
              </tr>
            </thead>
            <tbody>
              {players.map((p) => {
                const picked = isPlayerSelected(p);
                return (
                  <tr
                    key={p.player_id}
                    className="clickable"
                    style={picked ? { background: 'var(--accent-bg)' } : undefined}
                    onClick={() => togglePlayer(p)}
                  >
                    <td style={{ fontWeight: 650 }}>{p.name}</td>
                    <td className="dim">{roomLabel(p.room)}</td>
                    <td className="num">{fmtInt(p.hands)}</td>
                    <td className="num dim">
                      {fmtPct(p.vpip_pct, 0)} / {fmtPct(p.pfr_pct, 0)}
                    </td>
                    <td style={{ textAlign: 'right' }}>
                      {picked ? (
                        <span className="pd-badge green" style={{ fontSize: 10.5 }}>
                          <Check size={11} style={{ marginRight: 3 }} />
                          {tr('Добавлен', 'Added')}
                        </span>
                      ) : (
                        <span className="pd-badge gold" style={{ fontSize: 10.5 }}>
                          <Plus size={11} style={{ marginRight: 2 }} />
                          {tr('Добавить', 'Add')}
                        </span>
                      )}
                    </td>
                  </tr>
                );
              })}
              {loadingPlayers ? (
                <tr>
                  <td colSpan={5} className="dim" style={{ textAlign: 'center', padding: 18 }}>
                    {tr('Поиск игроков по базе…', 'Searching database…')}
                  </td>
                </tr>
              ) : players.length === 0 ? (
                <tr>
                  <td colSpan={5} className="dim" style={{ textAlign: 'center', padding: 18 }}>
                    {tr('Никого не найдено', 'No matching players')}
                  </td>
                </tr>
              ) : players.length < totalPlayers ? (
                <tr>
                  <td colSpan={5} style={{ textAlign: 'center', padding: 8 }}>
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      disabled={loadingMore}
                      onClick={(e) => {
                        e.stopPropagation();
                        void handleLoadMore();
                      }}
                    >
                      {loadingMore
                        ? tr('Загрузка…', 'Loading…')
                        : tr(
                            `Показать ещё (показано ${fmtInt(players.length)} из ${fmtInt(totalPlayers)})`,
                            `Load more (showing ${fmtInt(players.length)} of ${fmtInt(totalPlayers)})`
                          )}
                    </button>
                  </td>
                </tr>
              ) : null}
            </tbody>
          </table>
        </div>

        {/* Collapsible Manual Bulk Paste (optional power-user entry) */}
        <div style={{ borderTop: '1px solid var(--line)', paddingTop: 6 }}>
          <button
            type="button"
            className="pd-btn xs ghost"
            onClick={() => setManualOpen((v) => !v)}
            style={{ gap: 5, color: 'var(--dim)' }}
          >
            {manualOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
            {tr('Вставить список вручную', 'Paste list manually')}
          </button>
          {manualOpen ? (
            <div style={{ display: 'grid', gap: 7, marginTop: 7 }}>
              <div style={{ display: 'flex', gap: 8, alignItems: 'center', flexWrap: 'wrap' }}>
                <PdSelect
                  size="sm"
                  ariaLabel={tr('Рум для ручных ников', 'Room for manual nicks')}
                  style={{ width: 155 }}
                  value={manualRoom}
                  options={ALIAS_ROOM_OPTIONS}
                  onChange={setManualRoom}
                />
                <textarea
                  className="pd-input"
                  rows={2}
                  style={{ flex: '1 1 220px', resize: 'vertical', minHeight: 34 }}
                  value={manualText}
                  onChange={(e) => setManualText(e.target.value)}
                  placeholder={tr(
                    'Ники через запятую или с новой строки (Nick1, Nick2…)',
                    'Nicknames separated by comma or newline (Nick1, Nick2…)'
                  )}
                />
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={!manualText.trim()}
                  onClick={handleAddManualNicks}
                >
                  <Plus size={13} />
                  {tr('Добавить', 'Add')}
                </button>
              </div>
            </div>
          ) : null}
        </div>
      </div>

      <Modal
        open={discardConfirmOpen}
        onClose={() => setDiscardConfirmOpen(false)}
        title={tr('Несохранённые изменения', 'Unsaved Changes')}
        footer={
          <>
            <button type="button" className="pd-btn" onClick={() => setDiscardConfirmOpen(false)}>
              {tr('Продолжить редактирование', 'Keep Editing')}
            </button>
            <button
              type="button"
              className="pd-btn danger"
              onClick={() => {
                setDiscardConfirmOpen(false);
                onClose();
              }}
            >
              {tr('Закрыть без сохранения', 'Discard Changes')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {tr(
            'Закрыть редактор без сохранения изменений алиаса?',
            'Close editor without saving alias changes?'
          )}
        </p>
      </Modal>
    </Modal>
  );
};
