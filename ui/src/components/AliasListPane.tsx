import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  CheckSquare,
  ExternalLink,
  FolderDown,
  Pencil,
  Plus,
  Search,
  Square,
  Trash2,
} from 'lucide-react';
import { api } from '../api/client';
import type { AliasDto } from '../api/types';
import { useI18n } from '../i18n';
import { fmtInt, roomLabel } from '../utils/format';
import { Modal } from './Modal';

type AliasFilterChip = 'all' | 'with_hands' | 'empty';

interface AliasListPaneProps {
  aliases: AliasDto[];
  activeAliasId?: number | null;
  maxHeight?: number | string;
  autoFocusSearch?: boolean;
  emptyText?: string;
  onSelectAlias?: (alias: AliasDto) => void;
  onEditAlias: (alias: AliasDto) => void;
  onDetachAlias?: (alias: AliasDto) => void;
  onCreateAlias?: () => void;
  onOpenH2nImport?: () => void;
  onDeleted?: () => Promise<void> | void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const AliasListPane: React.FC<AliasListPaneProps> = ({
  aliases,
  activeAliasId = null,
  maxHeight,
  autoFocusSearch = false,
  emptyText,
  onSelectAlias,
  onEditAlias,
  onDetachAlias,
  onCreateAlias,
  onOpenH2nImport,
  onDeleted,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [search, setSearch] = useState('');
  const [chip, setChip] = useState<AliasFilterChip>('all');
  const [selectedIds, setSelectedIds] = useState<Set<number>>(() => new Set());
  const [confirmTargets, setConfirmTargets] = useState<AliasDto[] | null>(null);
  const [deleting, setDeleting] = useState(false);
  const lastIdxRef = useRef<number | null>(null);

  // Drop stale selections whenever aliases list changes (e.g. DB switch or delete)
  useEffect(() => {
    const valid = new Set(aliases.map((a) => a.alias_id));
    setSelectedIds((prev) => {
      if (prev.size === 0) return prev;
      let changed = false;
      const next = new Set<number>();
      for (const id of prev) {
        if (valid.has(id)) next.add(id);
        else changed = true;
      }
      return changed ? next : prev;
    });
    lastIdxRef.current = null;
  }, [aliases]);

  const counts = useMemo(() => {
    let withHands = 0;
    let empty = 0;
    for (const a of aliases) {
      if ((a.total_hands ?? 0) > 0) withHands += 1;
      else empty += 1;
    }
    return { all: aliases.length, withHands, empty };
  }, [aliases]);

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return aliases.filter((a) => {
      const hands = a.total_hands ?? 0;
      if (chip === 'with_hands' && hands <= 0) return false;
      if (chip === 'empty' && hands > 0) return false;
      if (!q) return true;
      return (
        a.name.toLowerCase().includes(q) ||
        a.members.some(
          (m) =>
            m.player_name.toLowerCase().includes(q) ||
            roomLabel(m.room).toLowerCase().includes(q) ||
            m.room.toLowerCase().includes(q)
        )
      );
    });
  }, [aliases, chip, search]);

  const toggleChecked = (idx: number, aliasId: number, shiftKey: boolean) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      const wantSelect = !prev.has(aliasId);
      if (shiftKey && lastIdxRef.current != null && filtered.length > 0) {
        const lo = Math.max(0, Math.min(lastIdxRef.current, idx));
        const hi = Math.min(filtered.length - 1, Math.max(lastIdxRef.current, idx));
        for (let i = lo; i <= hi; i += 1) {
          if (wantSelect) next.add(filtered[i].alias_id);
          else next.delete(filtered[i].alias_id);
        }
      } else {
        if (wantSelect) next.add(aliasId);
        else next.delete(aliasId);
      }
      return next;
    });
    lastIdxRef.current = idx;
  };

  const allFilteredSelected =
    filtered.length > 0 && filtered.every((a) => selectedIds.has(a.alias_id));

  const toggleSelectAllFiltered = () => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (allFilteredSelected) {
        for (const a of filtered) next.delete(a.alias_id);
      } else {
        for (const a of filtered) next.add(a.alias_id);
      }
      return next;
    });
  };

  const selectedAliases = useMemo(
    () => filtered.filter((a) => selectedIds.has(a.alias_id)),
    [filtered, selectedIds]
  );

  const handleConfirmDelete = async () => {
    if (!confirmTargets || confirmTargets.length === 0 || deleting) return;
    setDeleting(true);
    try {
      const ids = confirmTargets.map((a) => a.alias_id);
      const res = await api.batchDeleteAliases(ids);
      setSelectedIds((prev) => {
        const next = new Set(prev);
        for (const id of ids) next.delete(id);
        return next;
      });
      const deletedLabel =
        confirmTargets.length === 1
          ? tr(`Алиас «${confirmTargets[0].name}» удалён`, `Deleted alias "${confirmTargets[0].name}"`)
          : tr(`Удалено алиасов: ${res.deleted_count}`, `Deleted aliases: ${res.deleted_count}`);
      setConfirmTargets(null);
      await onDeleted?.();
      onNotify('info', deletedLabel);
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось удалить алиасы', 'Failed to delete aliases')
      );
    } finally {
      setDeleting(false);
    }
  };

  return (
    <div style={{ display: 'grid', gap: 8, minHeight: 0 }}>
      {/* Search + Quick Actions */}
      <div className="form-inline" style={{ gap: 6, flexWrap: 'wrap' }}>
        <div style={{ position: 'relative', flex: '1 1 200px', display: 'flex', alignItems: 'center' }}>
          <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
          <input
            className="pd-input"
            style={{ width: '100%', paddingLeft: 28 }}
            value={search}
            autoFocus={autoFocusSearch}
            onChange={(e) => {
              setSearch(e.target.value);
              lastIdxRef.current = null;
            }}
            placeholder={tr('Поиск алиасов по названию или нику…', 'Search aliases by name or nick…')}
          />
        </div>
        {onCreateAlias ? (
          <button type="button" className="pd-btn sm gold" onClick={onCreateAlias}>
            <Plus size={13} />
            {tr('Создать', 'Create')}
          </button>
        ) : null}
        {onOpenH2nImport ? (
          <button type="button" className="pd-btn sm" onClick={onOpenH2nImport}>
            <FolderDown size={13} />
            {tr('Импорт H2N3…', 'Import H2N3…')}
          </button>
        ) : null}
      </div>

      {/* Filter Chips & Bulk Toggle */}
      {aliases.length > 0 ? (
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'space-between',
            gap: 8,
            flexWrap: 'wrap',
          }}
        >
          <div className="pd-seg" role="group" aria-label={tr('Фильтр алиасов', 'Filter aliases')}>
            <button type="button" aria-pressed={chip === 'all'} onClick={() => setChip('all')}>
              {tr('Все', 'All')} ({fmtInt(counts.all)})
            </button>
            <button
              type="button"
              aria-pressed={chip === 'with_hands'}
              onClick={() => setChip('with_hands')}
            >
              {tr('С руками', 'With hands')} ({fmtInt(counts.withHands)})
            </button>
            <button
              type="button"
              aria-pressed={chip === 'empty'}
              onClick={() => setChip('empty')}
            >
              {tr('Пустые', 'Empty')} ({fmtInt(counts.empty)})
            </button>
          </div>

          <button
            type="button"
            className="pd-btn xs ghost"
            disabled={filtered.length === 0}
            onClick={toggleSelectAllFiltered}
            title={tr(
              'Совет: используйте Shift+клик для выделения диапазона',
              'Tip: Shift+click checkboxes to select a range'
            )}
          >
            {allFilteredSelected ? <CheckSquare size={12} /> : <Square size={12} />}
            <span>
              {allFilteredSelected
                ? tr('Снять выделение', 'Unselect all')
                : tr(`Выбрать все (${filtered.length})`, `Select all (${filtered.length})`)}
            </span>
          </button>
        </div>
      ) : null}

      {/* List */}
      <div
        style={{
          display: 'grid',
          gap: 6,
          maxHeight: maxHeight ?? undefined,
          overflowY: maxHeight != null ? 'auto' : undefined,
          alignContent: 'start',
          paddingRight: maxHeight != null ? 2 : 0,
        }}
      >
        {aliases.length === 0 ? (
          <div className="pd-empty" style={{ display: 'grid', gap: 10, justifyItems: 'center' }}>
            <span>
              {emptyText ??
                tr(
                  'Алиасов пока нет. Объедините несколько ников в один профиль.',
                  'No aliases yet. Combine multiple nicknames into one profile.'
                )}
            </span>
            {(onCreateAlias || onOpenH2nImport) ? (
              <div style={{ display: 'inline-flex', gap: 8, flexWrap: 'wrap', justifyContent: 'center' }}>
                {onCreateAlias ? (
                  <button type="button" className="pd-btn sm gold" onClick={onCreateAlias}>
                    <Plus size={13} />
                    {tr('Создать первый алиас', 'Create First Alias')}
                  </button>
                ) : null}
                {onOpenH2nImport ? (
                  <button type="button" className="pd-btn sm" onClick={onOpenH2nImport}>
                    <FolderDown size={13} />
                    {tr('Импорт из H2N3…', 'Import from H2N3…')}
                  </button>
                ) : null}
              </div>
            ) : null}
          </div>
        ) : filtered.length === 0 ? (
          <div className="pd-empty">
            {tr('По текущему фильтру алиасов не найдено.', 'No aliases match the current filter.')}
          </div>
        ) : (
          filtered.map((a, idx) => {
            const isChecked = selectedIds.has(a.alias_id);
            const isAct = a.alias_id === activeAliasId;
            const matched = a.matched_members ?? a.members.filter((m) => m.player_id != null).length;
            const totalH = a.total_hands ?? 0;
            return (
              <div
                key={a.alias_id}
                style={{
                  display: 'grid',
                  gridTemplateColumns: 'auto minmax(0, 1fr) auto',
                  gap: 8,
                  alignItems: 'center',
                  padding: '6px 9px',
                  borderRadius: 8,
                  border: isAct
                    ? '1px solid var(--accent-border)'
                    : isChecked
                      ? '1px solid var(--line-3)'
                      : '1px solid var(--line)',
                  background: isAct
                    ? 'var(--accent-bg)'
                    : isChecked
                      ? 'var(--panel-2)'
                      : 'var(--surface-sub)',
                }}
              >
                <input
                  type="checkbox"
                  checked={isChecked}
                  aria-label={tr(`Выбрать алиас ${a.name}`, `Select alias ${a.name}`)}
                  onClick={(e) => {
                    e.stopPropagation();
                    toggleChecked(idx, a.alias_id, e.shiftKey);
                  }}
                  onChange={() => {}}
                />

                <button
                  type="button"
                  style={{
                    all: 'unset',
                    cursor: 'pointer',
                    display: 'grid',
                    gap: 3,
                    minWidth: 0,
                  }}
                  onClick={() => {
                    if (onSelectAlias) onSelectAlias(a);
                    else onEditAlias(a);
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                    <b
                      style={{
                        overflow: 'hidden',
                        textOverflow: 'ellipsis',
                        whiteSpace: 'nowrap',
                        fontSize: 13,
                      }}
                    >
                      {a.name}
                    </b>
                    <span className="pd-badge num" style={{ flex: 'none' }}>
                      {fmtInt(totalH)} {tr('рук', 'hands')}
                    </span>
                  </div>
                  <div className="faint" style={{ fontSize: 11.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                    {tr('Ников:', 'Nicks:')} {a.members.length} ({tr('в базе:', 'matched:')} {matched}) ·{' '}
                    {a.members
                      .slice(0, 3)
                      .map((m) => `${m.player_name} (${roomLabel(m.room)})`)
                      .join(', ')}
                    {a.members.length > 3 ? ` +${a.members.length - 3}` : ''}
                  </div>
                </button>

                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                  {onDetachAlias ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost icon-only"
                      title={tr('Открыть попап алиаса в отдельном окне', 'Open alias popup in separate window')}
                      aria-label={tr(`Открыть ${a.name} в новом окне`, `Pop out ${a.name}`)}
                      onClick={() => onDetachAlias(a)}
                    >
                      <ExternalLink size={12} />
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    title={tr('Редактировать состав алиаса', 'Edit alias members')}
                    aria-label={tr(`Редактировать ${a.name}`, `Edit ${a.name}`)}
                    onClick={() => onEditAlias(a)}
                  >
                    <Pencil size={12} />
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    title={tr('Удалить алиас', 'Delete alias')}
                    aria-label={tr(`Удалить ${a.name}`, `Delete ${a.name}`)}
                    onClick={() => setConfirmTargets([a])}
                  >
                    <Trash2 size={12} />
                  </button>
                </div>
              </div>
            );
          })
        )}
      </div>

      {/* Sticky Batch Selection Bar */}
      {selectedAliases.length > 0 ? (
        <div
          style={{
            position: 'sticky',
            bottom: 0,
            zIndex: 4,
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'space-between',
            gap: 8,
            padding: '7px 10px',
            borderRadius: 8,
            background: 'var(--surface-popover)',
            border: '1px solid var(--line-3)',
            boxShadow: 'var(--shadow-md)',
          }}
        >
          <span style={{ fontSize: 12.5 }}>
            {tr('Выбрано:', 'Selected:')} <b>{fmtInt(selectedAliases.length)}</b>
          </span>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <button
              type="button"
              className="pd-btn xs ghost"
              onClick={() => setSelectedIds(new Set())}
            >
              {tr('Снять выбор', 'Clear')}
            </button>
            <button
              type="button"
              className="pd-btn xs danger"
              onClick={() => setConfirmTargets(selectedAliases)}
            >
              <Trash2 size={12} />
              {tr(
                `Удалить выбранные (${selectedAliases.length})`,
                `Delete Selected (${selectedAliases.length})`
              )}
            </button>
          </div>
        </div>
      ) : null}

      {/* Dark Confirmation Modal (replaces window.confirm) */}
      <Modal
        open={Boolean(confirmTargets && confirmTargets.length > 0)}
        onClose={() => {
          if (!deleting) setConfirmTargets(null);
        }}
        title={
          confirmTargets && confirmTargets.length === 1
            ? tr('Удалить алиас?', 'Delete Alias?')
            : tr('Удалить выбранные алиасы?', 'Delete Selected Aliases?')
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn"
              disabled={deleting}
              onClick={() => setConfirmTargets(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn danger"
              disabled={deleting}
              onClick={() => void handleConfirmDelete()}
            >
              <Trash2 size={13} />
              {deleting
                ? tr('Удаление…', 'Deleting…')
                : confirmTargets && confirmTargets.length > 1
                  ? tr(`Удалить (${confirmTargets.length})`, `Delete (${confirmTargets.length})`)
                  : tr('Удалить', 'Delete')}
            </button>
          </>
        }
      >
        <div style={{ display: 'grid', gap: 8, fontSize: 13 }}>
          {confirmTargets && confirmTargets.length === 1 ? (
            <p style={{ margin: 0 }}>
              {tr(
                `Удалить алиас «${confirmTargets[0].name}»? Никнеймы и раздачи в базе не пострадают.`,
                `Delete alias "${confirmTargets[0].name}"? Players and hands in your database will not be affected.`
              )}
            </p>
          ) : (
            <p style={{ margin: 0 }}>
              {tr(
                `Будет удалено алиасов: ${confirmTargets?.length ?? 0}. Игроки и раздачи в базе останутся нетронутыми.`,
                `This will delete ${confirmTargets?.length ?? 0} aliases. Players and hands in your database will remain intact.`
              )}
            </p>
          )}
        </div>
      </Modal>
    </div>
  );
};
