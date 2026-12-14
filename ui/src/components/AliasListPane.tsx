import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  ChevronDown,
  ChevronRight,
  ExternalLink,
  Folder,
  FolderDown,
  FolderInput,
  FolderPlus,
  Pencil,
  Plus,
  Search,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import type { AliasDto } from '../api/types';
import { useI18n } from '../i18n';
import { fmtInt, roomLabel } from '../utils/format';
import {
  collectAllGroupNames,
  computePrefixGroups,
  groupItemsByFolder,
  matchesMultiTokenSearch,
  normalizeGroupPath,
} from '../utils/listGrouping';
import { Modal } from './Modal';
import { PdSelect, PathTailText } from './PdSelect';
import {
  AutoPrefixGroupModal,
  BatchMoveFolderModal,
  ConfirmDeleteFolderModal,
  FolderPromptModal,
} from './SubjectGroupModals';

type AliasFilterChip = 'all' | 'with_hands' | 'empty';

interface AliasListPaneProps {
  aliases: AliasDto[];
  folders?: string[];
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
  folders = [],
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
  const [groupFilter, setGroupFilter] = useState<string>('__all__');
  const [collapsedFolders, setCollapsedFolders] = useState<Record<string, boolean>>({});
  const [selectedIds, setSelectedIds] = useState<Set<number>>(() => new Set());
  const [confirmTargets, setConfirmTargets] = useState<AliasDto[] | null>(null);
  const [folderModal, setFolderModal] = useState<
    { kind: 'create' } | { kind: 'rename'; oldName: string } | null
  >(null);
  const [deleteFolderName, setDeleteFolderName] = useState<string | null>(null);
  const [moveModalOpen, setMoveModalOpen] = useState(false);
  const [autoGroupOpen, setAutoGroupOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const lastIdxRef = useRef<number | null>(null);

  const allGroupNames = useMemo(
    () => collectAllGroupNames(aliases, folders),
    [aliases, folders]
  );

  useEffect(() => {
    if (
      groupFilter !== '__all__' &&
      groupFilter !== '__ungrouped__' &&
      !allGroupNames.includes(groupFilter)
    ) {
      setGroupFilter('__all__');
    }
  }, [allGroupNames, groupFilter]);

  const counts = useMemo(() => {
    let withHands = 0;
    let empty = 0;
    for (const a of aliases) {
      if ((a.total_hands ?? 0) > 0) withHands += 1;
      else empty += 1;
    }
    return { all: aliases.length, withHands, empty };
  }, [aliases]);

  const plannedPrefixGroups = useMemo(() => computePrefixGroups(aliases, 2), [aliases]);

  const searchHaystackById = useMemo(() => {
    const map = new Map<number, string>();
    for (const a of aliases) {
      const gf = normalizeGroupPath(a.folder);
      const memberHay = a.members
        .map((m) => `${m.player_name} ${roomLabel(m.room)}`)
        .join(' ');
      map.set(a.alias_id, `${a.name} ${gf} ${memberHay}`);
    }
    return map;
  }, [aliases]);

  const filtered = useMemo(() => {
    return aliases.filter((a) => {
      if (chip === 'with_hands' && (a.total_hands ?? 0) <= 0) return false;
      if (chip === 'empty' && (a.total_hands ?? 0) > 0) return false;
      const gf = normalizeGroupPath(a.folder);
      if (groupFilter === '__ungrouped__' && gf) return false;
      if (
        groupFilter !== '__all__' &&
        groupFilter !== '__ungrouped__' &&
        gf !== groupFilter
      ) {
        return false;
      }
      if (!search.trim()) return true;
      return matchesMultiTokenSearch(searchHaystackById.get(a.alias_id) ?? `${a.name} ${gf}`, search);
    });
  }, [aliases, chip, groupFilter, search, searchHaystackById]);

  useEffect(() => {
    const visibleSet = new Set(filtered.map((a) => a.alias_id));
    setSelectedIds((prev) => {
      let changed = false;
      const next = new Set<number>();
      for (const id of prev) {
        if (visibleSet.has(id)) next.add(id);
        else changed = true;
      }
      return changed ? next : prev;
    });
    lastIdxRef.current = null;
  }, [filtered]);

  const grouped = useMemo(() => {
    const showDeclared = !search.trim() && chip === 'all' && groupFilter === '__all__';
    return groupItemsByFolder(filtered, allGroupNames, showDeclared);
  }, [filtered, allGroupNames, search, chip, groupFilter]);

  const flatRenderedOrder = useMemo(() => {
    const list: AliasDto[] = [];
    for (const b of grouped.folders) {
      if (!collapsedFolders[b.name]) list.push(...b.items);
    }
    list.push(...grouped.ungrouped);
    return list;
  }, [grouped, collapsedFolders]);

  const groupFilterOptions = useMemo(
    () => [
      { value: '__all__', label: tr('Все группы', 'All Groups') },
      { value: '__ungrouped__', label: tr('Без группы', 'Ungrouped') },
      ...allGroupNames.map((f) => ({ value: f, label: f })),
    ],
    [allGroupNames, tr]
  );

  const selectedList = useMemo(
    () => filtered.filter((a) => selectedIds.has(a.alias_id)),
    [filtered, selectedIds]
  );
  const allFilteredSelected =
    filtered.length > 0 && filtered.every((a) => selectedIds.has(a.alias_id));

  const toggleChecked = (rowIdx: number, aliasId: number, shiftKey: boolean) => {
    const anchorIdx = lastIdxRef.current;
    lastIdxRef.current = rowIdx;
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (shiftKey && anchorIdx != null && anchorIdx < flatRenderedOrder.length) {
        const lo = Math.min(anchorIdx, rowIdx);
        const hi = Math.max(anchorIdx, rowIdx);
        const targetState = !prev.has(aliasId);
        for (let i = lo; i <= hi; i += 1) {
          const id = flatRenderedOrder[i]?.alias_id;
          if (id != null) {
            if (targetState) next.add(id);
            else next.delete(id);
          }
        }
      } else if (next.has(aliasId)) {
        next.delete(aliasId);
      } else {
        next.add(aliasId);
      }
      return next;
    });
  };

  const toggleSelectAllFiltered = () => {
    if (allFilteredSelected) {
      setSelectedIds(new Set());
    } else {
      setSelectedIds(new Set(filtered.map((a) => a.alias_id)));
    }
  };

  const handleConfirmDelete = async () => {
    if (!confirmTargets || confirmTargets.length === 0 || busy) return;
    setBusy(true);
    try {
      const ids = confirmTargets.map((a) => a.alias_id);
      if (ids.length === 1) {
        await api.deleteAlias(ids[0]);
        onNotify(
          'info',
          tr(`Алиас «${confirmTargets[0].name}» удалён`, `Alias "${confirmTargets[0].name}" deleted`)
        );
      } else {
        const res = await api.batchDeleteAliases(ids);
        onNotify(
          'info',
          tr(`Удалено алиасов: ${res.deleted_count}`, `Deleted ${res.deleted_count} aliases`)
        );
      }
      setSelectedIds((prev) => {
        const next = new Set(prev);
        for (const id of ids) next.delete(id);
        return next;
      });
      setConfirmTargets(null);
      await onDeleted?.();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка удаления алиасов', 'Failed to delete aliases')
      );
    } finally {
      setBusy(false);
    }
  };

  const handleFolderSubmit = async (targetName: string) => {
    if (!folderModal || busy) return;
    setBusy(true);
    try {
      if (folderModal.kind === 'create') {
        await api.createResearchFolder('aliases', targetName);
        onNotify('good', tr(`Группа «${targetName}» создана`, `Group "${targetName}" created`));
      } else {
        await api.renameResearchFolder('aliases', folderModal.oldName, targetName);
        if (groupFilter === folderModal.oldName) {
          setGroupFilter(targetName);
        }
        onNotify(
          'good',
          tr(
            `Группа «${folderModal.oldName}» → «${targetName}»`,
            `Renamed "${folderModal.oldName}" → "${targetName}"`
          )
        );
      }
      setFolderModal(null);
      await onDeleted?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка операции с группой', 'Folder error'));
    } finally {
      setBusy(false);
    }
  };

  const handleConfirmDeleteFolder = async () => {
    if (!deleteFolderName || busy) return;
    setBusy(true);
    try {
      await api.deleteResearchFolder('aliases', deleteFolderName);
      if (groupFilter === deleteFolderName) {
        setGroupFilter('__all__');
      }
      onNotify(
        'info',
        tr(`Группа «${deleteFolderName}» удалена`, `Group "${deleteFolderName}" deleted`)
      );
      setDeleteFolderName(null);
      await onDeleted?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось удалить группу', 'Failed to delete group'));
    } finally {
      setBusy(false);
    }
  };

  const handleBatchMove = async (targetFolder: string) => {
    if (selectedList.length === 0 || busy) return;
    setBusy(true);
    try {
      const ids = selectedList.map((a) => a.alias_id);
      await api.batchMoveAliasesFolder(ids, targetFolder);
      onNotify(
        'good',
        targetFolder
          ? tr(`Перенесено в «${targetFolder}»: ${ids.length}`, `Moved ${ids.length} to "${targetFolder}"`)
          : tr(`Снята группа у ${ids.length} алиасов`, `Ungrouped ${ids.length} aliases`)
      );
      setMoveModalOpen(false);
      setSelectedIds(new Set());
      await onDeleted?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось перенести алиасы', 'Failed to move aliases'));
    } finally {
      setBusy(false);
    }
  };

  const handleAutoPrefixGroup = async () => {
    if (plannedPrefixGroups.length === 0 || busy) return;
    setBusy(true);
    try {
      for (const grp of plannedPrefixGroups) {
        await api.createResearchFolder('aliases', grp.prefix);
        await api.batchMoveAliasesFolder(
          grp.items.map((a) => a.alias_id),
          grp.prefix
        );
      }
      onNotify(
        'good',
        tr(
          `Создано групп по «|»: ${plannedPrefixGroups.length}`,
          `Created ${plannedPrefixGroups.length} groups by "|"`
        )
      );
      setAutoGroupOpen(false);
      await onDeleted?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка автогруппировки', 'Auto-grouping failed'));
    } finally {
      setBusy(false);
    }
  };

  let runningRowIdx = 0;

  const renderAliasRow = (a: AliasDto, showFolderBadge: boolean) => {
    const idx = runningRowIdx++;
    const isAct = activeAliasId != null && a.alias_id === activeAliasId;
    const isChecked = selectedIds.has(a.alias_id);
    const folderLabel = normalizeGroupPath(a.folder);
    const previewMembers = a.members
      .slice(0, 4)
      .map((m) => `${m.player_name} (${roomLabel(m.room)})`)
      .join(', ');
    const extraCount = a.members.length > 4 ? ` +${a.members.length - 4}` : '';

    return (
      <div
        key={a.alias_id}
        className={`grp-item-row ${isAct ? 'active' : isChecked ? 'selected' : ''}`}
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

        <div
          style={{
            minWidth: 0,
            cursor: 'pointer',
            display: 'grid',
            gap: 2,
          }}
          onClick={() => {
            if (onSelectAlias) onSelectAlias(a);
            else onEditAlias(a);
          }}
        >
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', minWidth: 0 }}>
            <b style={{ fontSize: 12.5, overflowWrap: 'anywhere' }}>{a.name}</b>
            <span className="pd-badge num" style={{ fontSize: 10 }}>
              {fmtInt(a.members.length)} {tr('ник.', 'nicks')}
            </span>
            {(a.total_hands ?? 0) > 0 ? (
              <span className="pd-badge gold num" style={{ fontSize: 10 }}>
                {fmtInt(a.total_hands ?? 0)} {tr('рук', 'hands')}
              </span>
            ) : (
              <span className="pd-badge" style={{ fontSize: 10, opacity: 0.75 }}>
                {tr('0 рук в БД', '0 hands in DB')}
              </span>
            )}
            {showFolderBadge && folderLabel ? (
              <span className="pd-badge blue" style={{ fontSize: 10 }}>
                <Folder size={9} />
                {folderLabel}
              </span>
            ) : null}
          </div>
          {a.members.length > 0 ? (
            <div
              className="faint"
              style={{
                fontSize: 11,
                whiteSpace: 'nowrap',
                overflow: 'hidden',
                textOverflow: 'ellipsis',
              }}
            >
              {previewMembers}
              {extraCount}
            </div>
          ) : null}
        </div>

        <div className="grp-item-actions">
          {onSelectAlias ? (
            <button
              type="button"
              className={`pd-btn xs ${isAct ? 'gold' : ''}`}
              onClick={() => onSelectAlias(a)}
            >
              {isAct ? <Check size={12} /> : null}
              {isAct ? tr('Выбран', 'Active') : tr('Выбрать', 'Select')}
            </button>
          ) : null}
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
            className="pd-btn xs ghost-danger icon-only"
            title={tr('Удалить алиас', 'Delete alias')}
            aria-label={tr(`Удалить ${a.name}`, `Delete ${a.name}`)}
            onClick={() => setConfirmTargets([a])}
          >
            <Trash2 size={12} />
          </button>
        </div>
      </div>
    );
  };

  const hasGroups = grouped.folders.length > 0;

  return (
    <div className="grp-pane">
      {/* Row 1: Search + Group filter + Group / Create / Import actions */}
      <div className="grp-toolbar">
        <div className="grp-search-wrap">
          <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
          <input
            className="pd-input"
            style={{ width: '100%', paddingLeft: 28, paddingRight: search ? 26 : 10 }}
            value={search}
            autoFocus={autoFocusSearch}
            onChange={(e) => {
              setSearch(e.target.value);
              lastIdxRef.current = null;
            }}
            placeholder={tr('Поиск по названию, группе или нику…', 'Search by name, group or nickname…')}
            aria-label={tr('Поиск по алиасам', 'Search aliases')}
          />
          {search ? (
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              style={{ position: 'absolute', right: 4 }}
              onClick={() => setSearch('')}
              aria-label={tr('Очистить поиск', 'Clear search')}
            >
              <X size={12} />
            </button>
          ) : null}
        </div>

        <PdSelect
          size="sm"
          style={{ width: 165 }}
          ariaLabel={tr('Фильтр по группе', 'Filter by group')}
          value={groupFilter}
          options={groupFilterOptions}
          onChange={setGroupFilter}
        />

        <button
          type="button"
          className="pd-btn sm"
          onClick={() => setFolderModal({ kind: 'create' })}
          title={tr('Создать новую группу алиасов', 'Create new alias group')}
        >
          <FolderPlus size={13} />
          {tr('Группа', 'Group')}
        </button>

        {plannedPrefixGroups.length > 0 ? (
          <button
            type="button"
            className="pd-btn sm"
            onClick={() => setAutoGroupOpen(true)}
            title={tr(
              'Сгруппировать алиасы с префиксом до символа «|»',
              'Group aliases by prefix before "|"'
            )}
          >
            <Sparkles size={13} style={{ color: 'var(--accent)' }} />
            {tr('Автогруппы по «|»', 'Auto-group "|"')}
          </button>
        ) : null}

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

      {/* Row 2: Hands filter + Select All */}
      <div className="grp-chips-row">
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
          <button type="button" aria-pressed={chip === 'empty'} onClick={() => setChip('empty')}>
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
            'Tip: use Shift+click to select a range'
          )}
        >
          {allFilteredSelected
            ? tr('Снять выделение', 'Deselect all')
            : tr(`Выбрать все (${fmtInt(filtered.length)})`, `Select all (${fmtInt(filtered.length)})`)}
        </button>
      </div>

      {/* Scrollable grouped list */}
      <div
        className="grp-scroll"
        style={maxHeight != null ? { maxHeight } : undefined}
      >
        {filtered.length === 0 && !hasGroups ? (
          <div style={{ textAlign: 'center', padding: '24px 12px', display: 'grid', gap: 10 }}>
            <div className="dim" style={{ fontSize: 12.5 }}>
              {aliases.length === 0
                ? emptyText ?? tr('Алиасов пока нет.', 'No aliases yet.')
                : tr('По фильтрам алиасов не найдено.', 'No aliases match current filters.')}
            </div>
            {aliases.length === 0 ? (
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
        ) : (
          <>
            {grouped.folders.map((grp) => {
              const isCollapsed = Boolean(collapsedFolders[grp.name]);
              return (
                <div key={grp.name} className="grp-folder-box">
                  <div className={`grp-folder-head ${isCollapsed ? 'collapsed' : ''}`}>
                    <button
                      type="button"
                      className="grp-folder-toggle"
                      title={grp.name}
                      onClick={() => {
                        lastIdxRef.current = null;
                        setCollapsedFolders((prev) => ({ ...prev, [grp.name]: !prev[grp.name] }));
                      }}
                    >
                      {isCollapsed ? <ChevronRight size={13} /> : <ChevronDown size={13} />}
                      <Folder size={13} style={{ color: 'var(--accent)', flex: 'none' }} />
                      <span style={{ minWidth: 0, flex: '1 1 auto', overflow: 'hidden' }}>
                        <PathTailText text={grp.name} />
                      </span>
                      <span className="pd-badge num" style={{ fontSize: 10 }}>
                        {fmtInt(grp.items.length)}
                      </span>
                    </button>
                    <div className="grp-item-actions">
                      <button
                        type="button"
                        className="pd-btn xs ghost icon-only"
                        title={tr('Переименовать группу', 'Rename group')}
                        aria-label={tr(`Переименовать группу ${grp.name}`, `Rename group ${grp.name}`)}
                        onClick={() => setFolderModal({ kind: 'rename', oldName: grp.name })}
                      >
                        <Pencil size={11} />
                      </button>
                      <button
                        type="button"
                        className="pd-btn xs ghost-danger icon-only"
                        title={tr('Удалить группу', 'Delete group')}
                        aria-label={tr(`Удалить группу ${grp.name}`, `Delete group ${grp.name}`)}
                        onClick={() => setDeleteFolderName(grp.name)}
                      >
                        <Trash2 size={11} />
                      </button>
                    </div>
                  </div>
                  {!isCollapsed ? (
                    <div className="grp-folder-body">
                      {grp.items.length === 0 ? (
                        <div className="faint" style={{ fontSize: 11.5, padding: '4px 6px' }}>
                          {tr('Пустая группа', 'Empty group')}
                        </div>
                      ) : (
                        grp.items.map((a) => renderAliasRow(a, false))
                      )}
                    </div>
                  ) : null}
                </div>
              );
            })}

            {grouped.ungrouped.length > 0 ? (
              hasGroups ? (
                <div className="grp-folder-box">
                  <div className="grp-folder-head">
                    <span className="dim" style={{ fontSize: 11.5, fontWeight: 700 }}>
                      {tr('Без группы', 'Ungrouped')} ({fmtInt(grouped.ungrouped.length)})
                    </span>
                  </div>
                  <div className="grp-folder-body">
                    {grouped.ungrouped.map((a) => renderAliasRow(a, false))}
                  </div>
                </div>
              ) : (
                <div style={{ display: 'grid', gap: 5 }}>
                  {grouped.ungrouped.map((a) => renderAliasRow(a, true))}
                </div>
              )
            ) : null}
          </>
        )}

        {/* Sticky batch actions */}
        {selectedList.length > 0 ? (
          <div className="grp-batch-bar">
            <span style={{ fontSize: 12, fontWeight: 650 }}>
              {tr(`Выбрано: ${fmtInt(selectedList.length)}`, `Selected: ${fmtInt(selectedList.length)}`)}
            </span>
            <div style={{ display: 'inline-flex', gap: 6, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => setSelectedIds(new Set())}
              >
                {tr('Снять', 'Clear')}
              </button>
              <button
                type="button"
                className="pd-btn xs"
                onClick={() => setMoveModalOpen(true)}
              >
                <FolderInput size={12} />
                {tr('В группу…', 'Move to group…')}
              </button>
              <button
                type="button"
                className="pd-btn xs danger"
                onClick={() => setConfirmTargets(selectedList)}
              >
                <Trash2 size={12} />
                {tr('Удалить выбранные', 'Delete selected')}
              </button>
            </div>
          </div>
        ) : null}
      </div>

      <Modal
        open={confirmTargets !== null}
        onClose={() => !busy && setConfirmTargets(null)}
        title={
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <Trash2 size={15} style={{ color: 'var(--a-allin)' }} />
            <span>
              {confirmTargets && confirmTargets.length === 1
                ? tr(`Удалить алиас «${confirmTargets[0].name}»?`, `Delete alias "${confirmTargets[0].name}"?`)
                : tr(
                    `Удалить выбранные алиасы (${confirmTargets?.length ?? 0})?`,
                    `Delete selected aliases (${confirmTargets?.length ?? 0})?`
                  )}
            </span>
          </span>
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm"
              disabled={busy}
              onClick={() => setConfirmTargets(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm danger"
              disabled={busy}
              onClick={() => void handleConfirmDelete()}
            >
              {busy ? tr('Удаление…', 'Deleting…') : tr('Удалить', 'Delete')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {tr(
            'Выбранные алиасы будут удалены из настроек. Игроки и раздачи в базе данных останутся нетронутыми.',
            'Selected aliases will be removed. Players and hands in your database remain untouched.'
          )}
        </p>
      </Modal>

      <FolderPromptModal
        mode={folderModal}
        busy={busy}
        onClose={() => setFolderModal(null)}
        onSubmit={handleFolderSubmit}
      />

      <ConfirmDeleteFolderModal
        folderName={deleteFolderName}
        busy={busy}
        onClose={() => setDeleteFolderName(null)}
        onConfirm={handleConfirmDeleteFolder}
      />

      <BatchMoveFolderModal
        open={moveModalOpen}
        count={selectedList.length}
        existingFolders={allGroupNames}
        busy={busy}
        onClose={() => setMoveModalOpen(false)}
        onMove={handleBatchMove}
      />

      <AutoPrefixGroupModal
        open={autoGroupOpen}
        planned={plannedPrefixGroups}
        busy={busy}
        onClose={() => setAutoGroupOpen(false)}
        onConfirm={handleAutoPrefixGroup}
      />
    </div>
  );
};
