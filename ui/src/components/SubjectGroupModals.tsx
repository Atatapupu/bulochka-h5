import React, { useEffect, useState } from 'react';
import { FolderInput, FolderPlus, Sparkles, Trash2 } from 'lucide-react';
import { useI18n } from '../i18n';
import type { PlannedPrefixGroup } from '../utils/listGrouping';
import { normalizeGroupPath } from '../utils/listGrouping';
import { Modal } from './Modal';
import { PdSelect } from './PdSelect';

export const FolderPromptModal: React.FC<{
  mode: { kind: 'create' } | { kind: 'rename'; oldName: string } | null;
  busy?: boolean;
  onClose: () => void;
  onSubmit: (folderName: string) => Promise<void> | void;
}> = ({ mode, busy = false, onClose, onSubmit }) => {
  const { tr } = useI18n();
  const [draft, setDraft] = useState('');

  useEffect(() => {
    if (!mode) return;
    setDraft(mode.kind === 'rename' ? mode.oldName : '');
  }, [mode]);

  const clean = normalizeGroupPath(draft);
  const unchanged = mode?.kind === 'rename' && clean === normalizeGroupPath(mode.oldName);

  return (
    <Modal
      open={mode !== null}
      onClose={() => !busy && onClose()}
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <FolderPlus size={15} style={{ color: 'var(--accent)' }} />
          <span>
            {mode?.kind === 'rename'
              ? tr(`Переименовать группу «${mode.oldName}»`, `Rename group "${mode.oldName}"`)
              : tr('Новая группа', 'New Group')}
          </span>
        </span>
      }
      footer={
        <>
          <button type="button" className="pd-btn sm" disabled={busy} onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn sm gold"
            disabled={busy || !clean || unchanged}
            onClick={() => void onSubmit(clean)}
          >
            {busy
              ? tr('Сохранение…', 'Saving…')
              : mode?.kind === 'rename'
                ? tr('Переименовать', 'Rename')
                : tr('Создать', 'Create')}
          </button>
        </>
      }
    >
      <div className="form-row" style={{ margin: 0 }}>
        <label>{tr('Название группы', 'Group name')}</label>
        <input
          className="pd-input"
          value={draft}
          autoFocus
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && clean && !unchanged && !busy) {
              e.preventDefault();
              void onSubmit(clean);
            }
          }}
          placeholder={tr('Напр. PS10 GROUP или NL500 Regs', 'e.g. PS10 GROUP or NL500 Regs')}
        />
      </div>
    </Modal>
  );
};

export const BatchMoveFolderModal: React.FC<{
  open: boolean;
  count: number;
  existingFolders: string[];
  busy?: boolean;
  onClose: () => void;
  onMove: (targetFolder: string) => Promise<void> | void;
}> = ({ open, count, existingFolders, busy = false, onClose, onMove }) => {
  const { tr } = useI18n();
  const [pickMode, setPickMode] = useState<string>('__none__');
  const [newName, setNewName] = useState('');

  useEffect(() => {
    if (!open) return;
    setPickMode(existingFolders[0] ?? '__new__');
    setNewName('');
  }, [open, existingFolders]);

  const resolvedTarget =
    pickMode === '__none__'
      ? ''
      : pickMode === '__new__'
        ? normalizeGroupPath(newName)
        : pickMode;
  const canConfirm = pickMode !== '__new__' || resolvedTarget.length > 0;

  return (
    <Modal
      open={open}
      onClose={() => !busy && onClose()}
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <FolderInput size={15} style={{ color: 'var(--accent)' }} />
          <span>{tr(`Перенести в группу (${count})`, `Move to Group (${count})`)}</span>
        </span>
      }
      footer={
        <>
          <button type="button" className="pd-btn sm" disabled={busy} onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn sm gold"
            disabled={busy || !canConfirm}
            onClick={() => void onMove(resolvedTarget)}
          >
            {busy ? tr('Перенос…', 'Moving…') : tr('Перенести', 'Move')}
          </button>
        </>
      }
    >
      <div className="form-grid" style={{ gap: 10 }}>
        <div className="form-row" style={{ margin: 0 }}>
          <label>{tr('Целевая группа', 'Target group')}</label>
          <PdSelect
            fullWidth
            size="sm"
            ariaLabel={tr('Целевая группа', 'Target group')}
            value={pickMode}
            options={[
              { value: '__none__', label: tr('Без группы (в корень)', 'Ungrouped (root)') },
              ...existingFolders.map((f) => ({ value: f, label: f })),
              { value: '__new__', label: tr('+ Создать новую группу…', '+ Create new group…') },
            ]}
            onChange={setPickMode}
          />
        </div>
        {pickMode === '__new__' ? (
          <div className="form-row" style={{ margin: 0 }}>
            <label>{tr('Название новой группы', 'New group name')}</label>
            <input
              className="pd-input"
              value={newName}
              autoFocus
              onChange={(e) => setNewName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && resolvedTarget && !busy) {
                  e.preventDefault();
                  void onMove(resolvedTarget);
                }
              }}
              placeholder={tr('Название группы…', 'Group name…')}
            />
          </div>
        ) : null}
      </div>
    </Modal>
  );
};

export const AutoPrefixGroupModal: React.FC<{
  open: boolean;
  planned: PlannedPrefixGroup<{ name: string }>[];
  busy?: boolean;
  onClose: () => void;
  onConfirm: () => Promise<void> | void;
}> = ({ open, planned, busy = false, onClose, onConfirm }) => {
  const { tr } = useI18n();
  const totalMoved = planned.reduce((s, g) => s + g.items.length, 0);

  return (
    <Modal
      open={open}
      onClose={() => !busy && onClose()}
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <Sparkles size={15} style={{ color: 'var(--accent)' }} />
          <span>{tr('Сгруппировать списки по префиксу «|»', 'Auto-group by "|" prefix')}</span>
        </span>
      }
      footer={
        <>
          <button type="button" className="pd-btn sm" disabled={busy} onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn sm gold"
            disabled={busy || planned.length === 0}
            onClick={() => void onConfirm()}
          >
            {busy
              ? tr('Группировка…', 'Grouping…')
              : tr(
                  `Создать ${planned.length} групп (${totalMoved} эл.)`,
                  `Create ${planned.length} groups (${totalMoved})`
                )}
          </button>
        </>
      }
    >
      <div className="form-grid" style={{ gap: 8 }}>
        <p style={{ margin: 0, fontSize: 12.5, color: 'var(--dim)' }}>
          {tr(
            'Найдены списки с общим префиксом до символа «|». После подтверждения они будут перенесены в указанные группы:',
            'Found lists sharing a prefix before "|". Confirming moves them into these folders:'
          )}
        </p>
        <div style={{ maxHeight: 240, overflowY: 'auto', display: 'grid', gap: 5 }}>
          {planned.map((g) => (
            <div
              key={g.prefix}
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 8,
                padding: '6px 9px',
                borderRadius: 7,
                background: 'var(--panel-2)',
                border: '1px solid var(--line)',
                fontSize: 12.5,
              }}
            >
              <b style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                {g.prefix}
              </b>
              <span className="pd-badge gold num" style={{ flex: 'none' }}>
                {g.items.length}
              </span>
            </div>
          ))}
        </div>
      </div>
    </Modal>
  );
};

export const ConfirmDeleteFolderModal: React.FC<{
  folderName: string | null;
  busy?: boolean;
  onClose: () => void;
  onConfirm: () => Promise<void> | void;
}> = ({ folderName, busy = false, onClose, onConfirm }) => {
  const { tr } = useI18n();
  return (
    <Modal
      open={folderName !== null}
      onClose={() => !busy && onClose()}
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <Trash2 size={15} style={{ color: 'var(--a-allin)' }} />
          <span>{tr(`Удалить группу «${folderName ?? ''}»?`, `Delete group "${folderName ?? ''}"?`)}</span>
        </span>
      }
      footer={
        <>
          <button type="button" className="pd-btn sm" disabled={busy} onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn sm danger"
            disabled={busy}
            onClick={() => void onConfirm()}
          >
            {busy ? tr('Удаление…', 'Deleting…') : tr('Удалить группу', 'Delete Group')}
          </button>
        </>
      }
    >
      <p style={{ margin: 0, fontSize: 13 }}>
        {tr(
          'Группа будет удалена, а все списки внутри перенесутся в «Без группы» без потери данных.',
          'The group folder will be removed; all lists inside remain untouched under Ungrouped.'
        )}
      </p>
    </Modal>
  );
};
