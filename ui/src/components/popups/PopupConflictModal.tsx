import React from 'react';
import { AlertTriangle, Copy, RefreshCw, SkipForward } from 'lucide-react';
import type { PopupConflictPolicy } from '../../api/types';
import { useI18n } from '../../i18n';
import { Modal } from '../Modal';

interface PopupConflictModalProps {
  open: boolean;
  conflicts: string[];
  busy?: boolean;
  onChoose: (policy: PopupConflictPolicy) => void;
  onCancel: () => void;
}

export const PopupConflictModal: React.FC<PopupConflictModalProps> = ({
  open,
  conflicts,
  busy = false,
  onChoose,
  onCancel,
}) => {
  const { tr } = useI18n();
  const previewNames = conflicts.slice(0, 8);
  const extraCount = Math.max(0, conflicts.length - previewNames.length);

  return (
    <Modal
      open={open}
      onClose={busy ? () => {} : onCancel}
      size="normal"
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <AlertTriangle size={16} style={{ color: 'var(--warn, #e5c07b)' }} />
          <span>{tr('Совпадение имён попапов', 'Popup Name Conflict')}</span>
        </span>
      }
      footer={
        <>
          <button
            type="button"
            className="pd-btn ghost"
            disabled={busy}
            onClick={onCancel}
          >
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn ghost"
            disabled={busy}
            onClick={() => onChoose('skip')}
            title={tr(
              'Оставить существующие попапы без изменений и не импортировать совпавшие',
              'Keep existing popups unchanged and skip conflicting ones'
            )}
          >
            <SkipForward size={13} />
            {tr('Пропустить совпавшие', 'Skip Existing')}
          </button>
          <button
            type="button"
            className="pd-btn"
            disabled={busy}
            onClick={() => onChoose('overwrite')}
            title={tr(
              'Заменить существующие одноимённые попапы версией из файла',
              'Overwrite existing popups with the imported version'
            )}
          >
            <RefreshCw size={13} />
            {tr('Обновить существующие', 'Overwrite Existing')}
          </button>
          <button
            type="button"
            className="pd-btn gold"
            disabled={busy}
            onClick={() => onChoose('rename')}
            title={tr(
              'Сохранить оба: существующий не трогается, новый получит суффикс (2)',
              'Keep both: existing popup stays untouched, imported copy gets a (2) suffix'
            )}
          >
            <Copy size={13} />
            {tr('Создать копии', 'Keep Both (Copy)')}
          </button>
        </>
      }
    >
      <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
        <div style={{ fontSize: 13, lineHeight: 1.45, color: 'var(--text)' }}>
          {tr(
            `В вашей конфигурации уже есть ${conflicts.length === 1 ? 'попап' : `попапы (${conflicts.length})`} с таким же названием. Выберите действие перед импортом:`,
            `Your configuration already contains ${conflicts.length === 1 ? 'a popup' : `${conflicts.length} popups`} with matching names. Choose how to handle duplicates:`
          )}
        </div>

        <div
          style={{
            display: 'flex',
            flexWrap: 'wrap',
            gap: 6,
            padding: '10px 12px',
            borderRadius: 8,
            background: 'var(--panel-2)',
            border: '1px solid var(--line)',
            maxHeight: 140,
            overflowY: 'auto',
          }}
        >
          {previewNames.map((name) => (
            <span key={name} className="pd-badge gold">
              {name}
            </span>
          ))}
          {extraCount > 0 ? (
            <span className="pd-badge">+{extraCount}</span>
          ) : null}
        </div>

        <div className="dim" style={{ fontSize: 12, lineHeight: 1.45 }}>
          {tr(
            'Рекомендуется «Создать копии» — ваши текущие попапы и правки гарантированно сохранятся.',
            '"Keep Both (Copy)" is recommended — your existing popups and edits remain untouched.'
          )}
        </div>
      </div>
    </Modal>
  );
};
