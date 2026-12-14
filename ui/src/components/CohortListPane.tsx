import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  ChevronDown,
  ChevronRight,
  ExternalLink,
  Folder,
  FolderInput,
  FolderPlus,
  Pencil,
  Search,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import type { CohortDto } from '../api/types';
import { useI18n } from '../i18n';
import { fmtInt } from '../utils/format';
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

type CohortModeFilter = 'all' | 'dynamic' | 'explicit';

interface CohortListPaneProps {
  cohorts: CohortDto[];
  folders?: string[];
  activeCohortId?: number | null;
  maxHeight?: number | string;
  autoFocusSearch?: boolean;
  emptyText?: string;
  onSelectCohort?: (cohort: CohortDto) => void;
  onDetachCohort?: (cohort: CohortDto) => void;
  onChanged?: () => Promise<void> | void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const CohortListPane: React.FC<CohortListPaneProps> = ({
  cohorts,
  folders = [],
  activeCohortId = null,
  maxHeight,
  autoFocusSearch = false,
  emptyText,
  onSelectCohort,
  onDetachCohort,
  onChanged,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [search, setSearch] = useState('');
  const [modeFilter, setModeFilter] = useState<CohortModeFilter>('all');
  const [groupFilter, setGroupFilter] = useState<string>('__all__');
  const [collapsedFolders, setCollapsedFolders] = useState<Record<string, boolean>>({});
  const [selectedIds, setSelectedIds] = useState<Set<number>>(() => new Set());
  const [confirmTargets, setConfirmTargets] = useState<CohortDto[] | null>(null);
  const [folderModal, setFolderModal] = useState<
    { kind: 'create' } | { kind: 'rename'; oldName: string } | null
  >(null);
  const [deleteFolderName, setDeleteFolderName] = useState<string | null>(null);
  const [moveModalOpen, setMoveModalOpen] = useState(false);
  const [autoGroupOpen, setAutoGroupOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const lastIdxRef = useRef<number | null>(null);

  const allGroupNames = useMemo(
    () => collectAllGroupNames(cohorts, folders),
    [cohorts, folders]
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
    let dynamic = 0;
    let explicit = 0;
    for (const c of cohorts) {
      if (c.mode === 'dynamic') dynamic += 1;
      else explicit += 1;
    }
    return { all: cohorts.length, dynamic, explicit };
  }, [cohorts]);

  const plannedPrefixGroups = useMemo(() => computePrefixGroups(cohorts, 2), [cohorts]);

  const filtered = useMemo(() => {
    return cohorts.filter((c) => {
      if (modeFilter === 'dynamic' && c.mode !== 'dynamic') return false;
      if (modeFilter === 'explicit' && c.mode !== 'explicit') return false;
      const gf = normalizeGroupPath(c.folder);
      if (groupFilter === '__ungrouped__' && gf) return false;
      if (
        groupFilter !== '__all__' &&
        groupFilter !== '__ungrouped__' &&
        gf !== groupFilter
      ) {
        return false;
      }
      if (!search.trim()) return true;
      const condHay = c.rule
        ? c.rule.conditions.map((cd) => `${cd.stat_id} ${cd.op} ${cd.value}`).join(' ')
        : '';
      const modeHay = c.mode === 'dynamic' ? 'dynamic динамическая' : 'explicit manual список вручную';
      return matchesMultiTokenSearch(`${c.name} ${gf} ${modeHay} ${condHay}`, search);
    });
  }, [cohorts, modeFilter, groupFilter, search]);

  // Prune hidden selection whenever filters change so batch actions never affect hidden rows.
  useEffect(() => {
    const visibleSet = new Set(filtered.map((c) => c.cohort_id));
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
    const showDeclared = !search.trim() && modeFilter === 'all' && groupFilter === '__all__';
    return groupItemsByFolder(filtered, allGroupNames, showDeclared);
  }, [filtered, allGroupNames, search, modeFilter, groupFilter]);

  const flatRenderedOrder = useMemo(() => {
    const list: CohortDto[] = [];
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
    () => filtered.filter((c) => selectedIds.has(c.cohort_id)),
    [filtered, selectedIds]
  );
  const allFilteredSelected =
    filtered.length > 0 && filtered.every((c) => selectedIds.has(c.cohort_id));

  const toggleChecked = (rowIdx: number, cohortId: number, shiftKey: boolean) => {
    const anchorIdx = lastIdxRef.current;
    lastIdxRef.current = rowIdx;
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (shiftKey && anchorIdx != null && anchorIdx < flatRenderedOrder.length) {
        const lo = Math.min(anchorIdx, rowIdx);
        const hi = Math.max(anchorIdx, rowIdx);
        const targetState = !prev.has(cohortId);
        for (let i = lo; i <= hi; i += 1) {
          const id = flatRenderedOrder[i]?.cohort_id;
          if (id != null) {
            if (targetState) next.add(id);
            else next.delete(id);
          }
        }
      } else if (next.has(cohortId)) {
        next.delete(cohortId);
      } else {
        next.add(cohortId);
      }
      return next;
    });
  };

  const handleToggleAllFiltered = () => {
    if (allFilteredSelected) {
      setSelectedIds(new Set());
    } else {
      setSelectedIds(new Set(filtered.map((c) => c.cohort_id)));
    }
  };

  const handleConfirmDelete = async () => {
    if (!confirmTargets || confirmTargets.length === 0 || busy) return;
    setBusy(true);
    try {
      const ids = confirmTargets.map((c) => c.cohort_id);
      if (ids.length === 1) {
        await api.deleteCohort(ids[0]);
        onNotify(
          'info',
          tr(`Когорта «${confirmTargets[0].name}» удалена`, `Cohort "${confirmTargets[0].name}" deleted`)
        );
      } else {
        const res = await api.batchDeleteCohorts(ids);
        onNotify(
          'info',
          tr(`Удалено когорт: ${res.deleted_count}`, `Deleted ${res.deleted_count} cohorts`)
        );
      }
      setSelectedIds((prev) => {
        const next = new Set(prev);
        for (const id of ids) next.delete(id);
        return next;
      });
      setConfirmTargets(null);
      await onChanged?.();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка удаления когорты', 'Failed to delete cohort')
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
        await api.createResearchFolder('cohorts', targetName);
        onNotify('good', tr(`Группа «${targetName}» создана`, `Group "${targetName}" created`));
      } else {
        await api.renameResearchFolder('cohorts', folderModal.oldName, targetName);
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
      await onChanged?.();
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
      await api.deleteResearchFolder('cohorts', deleteFolderName);
      if (groupFilter === deleteFolderName) {
        setGroupFilter('__all__');
      }
      onNotify(
        'info',
        tr(`Группа «${deleteFolderName}» удалена`, `Group "${deleteFolderName}" deleted`)
      );
      setDeleteFolderName(null);
      await onChanged?.();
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
      const ids = selectedList.map((c) => c.cohort_id);
      await api.batchMoveCohortsFolder(ids, targetFolder);
      onNotify(
        'good',
        targetFolder
          ? tr(`Перенесено в «${targetFolder}»: ${ids.length}`, `Moved ${ids.length} to "${targetFolder}"`)
          : tr(`Снята группа у ${ids.length} когорт`, `Ungrouped ${ids.length} cohorts`)
      );
      setMoveModalOpen(false);
      setSelectedIds(new Set());
      await onChanged?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось перенести когорты', 'Failed to move cohorts'));
    } finally {
      setBusy(false);
    }
  };

  const handleAutoPrefixGroup = async () => {
    if (plannedPrefixGroups.length === 0 || busy) return;
    setBusy(true);
    try {
      for (const grp of plannedPrefixGroups) {
        await api.createResearchFolder('cohorts', grp.prefix);
        await api.batchMoveCohortsFolder(
          grp.items.map((c) => c.cohort_id),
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
      await onChanged?.();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка автогруппировки', 'Auto-grouping failed'));
    } finally {
      setBusy(false);
    }
  };

  let runningRowIdx = 0;

  const renderCohortRow = (c: CohortDto, showFolderBadge: boolean) => {
    const idx = runningRowIdx++;
    const isAct = activeCohortId != null && c.cohort_id === activeCohortId;
    const isChecked = selectedIds.has(c.cohort_id);
    const folderLabel = normalizeGroupPath(c.folder);
    return (
      <div
        key={c.cohort_id}
        className={`grp-item-row ${isAct ? 'active' : isChecked ? 'selected' : ''}`}
      >
        <input
          type="checkbox"
          checked={isChecked}
          aria-label={tr(`Выбрать когорту ${c.name}`, `Select cohort ${c.name}`)}
          onClick={(e) => {
            e.stopPropagation();
            toggleChecked(idx, c.cohort_id, e.shiftKey);
          }}
          onChange={() => {}}
        />

        <div
          style={{
            minWidth: 0,
            cursor: onSelectCohort ? 'pointer' : 'default',
            display: 'grid',
            gap: 3,
          }}
          onClick={() => onSelectCohort?.(c)}
        >
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', minWidth: 0 }}>
            <b style={{ fontSize: 12.5, overflowWrap: 'anywhere' }}>{c.name}</b>
            <span className="pd-badge gold" style={{ fontSize: 10 }}>
              {c.mode === 'dynamic' ? tr('Динам.', 'Dynamic') : tr('Список', 'List')}
            </span>
            <span className="pd-badge num" style={{ fontSize: 10 }}>
              {fmtInt(c.member_count)} {tr('игр.', 'pl.')}
            </span>
            {showFolderBadge && folderLabel ? (
              <span className="pd-badge blue" style={{ fontSize: 10 }}>
                <Folder size={9} />
                {folderLabel}
              </span>
            ) : null}
          </div>
          {c.rule ? (
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, fontSize: 11, color: 'var(--dim)' }}>
              <span>min {fmtInt(c.rule.min_hands)}</span>
              {c.rule.conditions.map((cond, ci) => (
                <span key={ci} className="pd-badge" style={{ fontSize: 10, padding: '0 5px', height: 18 }}>
                  {cond.stat_id} {cond.op} {cond.value}
                </span>
              ))}
            </div>
          ) : null}
        </div>

        <div className="grp-item-actions">
          {onSelectCohort ? (
            <button
              type="button"
              className={`pd-btn xs ${isAct ? 'gold' : ''}`}
              onClick={() => onSelectCohort(c)}
            >
              {isAct ? <Check size={12} /> : null}
              {isAct ? tr('Выбрана', 'Active') : tr('Выбрать', 'Select')}
            </button>
          ) : null}
          {onDetachCohort ? (
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              title={tr('Открыть попап когорты в отдельном окне', 'Open cohort popup in separate window')}
              aria-label={tr(`Открыть ${c.name} в новом окне`, `Pop out ${c.name}`)}
              onClick={() => onDetachCohort(c)}
            >
              <ExternalLink size={12} />
            </button>
          ) : null}
          <button
            type="button"
            className="pd-btn xs ghost-danger icon-only"
            title={tr('Удалить когорту', 'Delete cohort')}
            aria-label={tr(`Удалить ${c.name}`, `Delete ${c.name}`)}
            onClick={() => setConfirmTargets([c])}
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
      {/* Row 1: Search + Group filter + Folder/AutoGroup actions */}
      <div className="grp-toolbar">
        <div className="grp-search-wrap">
          <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
          <input
            className="pd-input"
            style={{ width: '100%', paddingLeft: 28, paddingRight: search ? 26 : 10 }}
            value={search}
            autoFocus={autoFocusSearch}
            onChange={(e) => setSearch(e.target.value)}
            placeholder={tr('Поиск: ps10 30k ранний…', 'Search: ps10 30k…')}
            aria-label={tr('Поиск по когортам', 'Search cohorts')}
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
          style={{ width: 170 }}
          ariaLabel={tr('Фильтр по группе', 'Filter by group')}
          value={groupFilter}
          options={groupFilterOptions}
          onChange={setGroupFilter}
        />

        <button
          type="button"
          className="pd-btn sm"
          onClick={() => setFolderModal({ kind: 'create' })}
          title={tr('Создать новую группу когорт', 'Create new cohort group')}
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
              'Сгруппировать списки с префиксом до символа «|»',
              'Group lists by prefix before "|"'
            )}
          >
            <Sparkles size={13} style={{ color: 'var(--accent)' }} />
            {tr('Автогруппы по «|»', 'Auto-group "|"')}
          </button>
        ) : null}
      </div>

      {/* Row 2: Mode filter + Select All */}
      <div className="grp-chips-row">
        <div className="pd-seg" role="group" aria-label={tr('Фильтр когорт', 'Filter cohorts')}>
          <button
            type="button"
            aria-pressed={modeFilter === 'all'}
            onClick={() => setModeFilter('all')}
          >
            {tr('Все', 'All')} ({fmtInt(counts.all)})
          </button>
          <button
            type="button"
            aria-pressed={modeFilter === 'dynamic'}
            onClick={() => setModeFilter('dynamic')}
          >
            {tr('Динамические', 'Dynamic')} ({fmtInt(counts.dynamic)})
          </button>
          <button
            type="button"
            aria-pressed={modeFilter === 'explicit'}
            onClick={() => setModeFilter('explicit')}
          >
            {tr('Вручную', 'Manual')} ({fmtInt(counts.explicit)})
          </button>
        </div>

        <button
          type="button"
          className="pd-btn xs ghost"
          disabled={filtered.length === 0}
          onClick={handleToggleAllFiltered}
          title={tr(
            'Shift+клик по чекбоксу выделяет диапазон',
            'Shift+click selects a range'
          )}
        >
          {allFilteredSelected
            ? tr('Снять выделение', 'Deselect all')
            : tr(`Выбрать все (${fmtInt(filtered.length)})`, `Select all (${fmtInt(filtered.length)})`)}
        </button>
      </div>

      {/* Scrollable list with collapsible group folders */}
      <div
        className="grp-scroll"
        style={maxHeight != null ? { maxHeight } : undefined}
      >
        {filtered.length === 0 && !hasGroups ? (
          <div className="dim" style={{ textAlign: 'center', padding: '24px 12px', fontSize: 12.5 }}>
            {cohorts.length === 0
              ? emptyText ?? tr('Когорт пока нет.', 'No cohorts yet.')
              : tr('Ничего не найдено по фильтрам.', 'No cohorts match current filters.')}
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
                        grp.items.map((c) => renderCohortRow(c, false))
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
                    {grouped.ungrouped.map((c) => renderCohortRow(c, false))}
                  </div>
                </div>
              ) : (
                <div style={{ display: 'grid', gap: 5 }}>
                  {grouped.ungrouped.map((c) => renderCohortRow(c, true))}
                </div>
              )
            ) : null}
          </>
        )}

        {/* Sticky batch action toolbar */}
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
                ? tr(`Удалить когорту «${confirmTargets[0].name}»?`, `Delete cohort "${confirmTargets[0].name}"?`)
                : tr(
                    `Удалить выбранные когорты (${confirmTargets?.length ?? 0})?`,
                    `Delete selected cohorts (${confirmTargets?.length ?? 0})?`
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
            'Когорты будут удалены. Игроки и раздачи в базе останутся нетронутыми.',
            'Cohorts will be removed. Players and hands in the database stay untouched.'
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
