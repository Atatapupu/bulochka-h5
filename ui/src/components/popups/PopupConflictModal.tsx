import React from 'react';
import { AlertTriangle, Copy, RefreshCw, SkipForward } from 'lucide-react';
import type { PopupConflictPolicy } from '../../api/types';
import { useI18n } from '../../i18n';
import { Modal } from '../Modal';

interface PopupConflictModalProps {
  open: boolean;
  conflicts: string[];
  customStatConflicts?: string[];
  presetConflicts?: string[];
  aliasConflicts?: string[];
  sizingBucketsConflict?: boolean;
  busy?: boolean;
  onChoose: (policy: PopupConflictPolicy) => void;
  onCancel: () => void;
}

export const PopupConflictModal: React.FC<PopupConflictModalProps> = ({
  open,
  conflicts,
  customStatConflicts = [],
  presetConflicts = [],
  aliasConflicts = [],
  sizingBucketsConflict = false,
  busy = false,
  onChoose,
  onCancel,
}) => {
  const { tr } = useI18n();
  const sections: Array<{ title: string; items: string[] }> = [];
  if (conflicts.length > 0) {
    sections.push({ title: tr('Попапы', 'Popups'), items: conflicts });
  }
  if (customStatConflicts.length > 0) {
    sections.push({ title: tr('Пользовательские статы', 'Custom Stats'), items: customStatConflicts });
  }
  if (presetConflicts.length > 0) {
    sections.push({ title: tr('Шаблоны ресерча', 'Research Presets'), items: presetConflicts });
  }
  if (aliasConflicts.length > 0) {
    sections.push({ title: tr('Алиасы', 'Aliases'), items: aliasConflicts });
  }
  if (sizingBucketsConflict) {
    sections.push({
      title: tr('Диапазоны сайзингов', 'Sizing Buckets'),
      items: [tr('Настройки сайзингов отличаются', 'Sizing bucket thresholds differ')],
    });
  }
  const hasNonPopup =
    customStatConflicts.length > 0 ||
    presetConflicts.length > 0 ||
    aliasConflicts.length > 0 ||
    sizingBucketsConflict;
  const totalCount =
    conflicts.length +
    customStatConflicts.length +
    presetConflicts.length +
    aliasConflicts.length +
    (sizingBucketsConflict ? 1 : 0);

  return (
    <Modal
      open={open}
      onClose={busy ? () => {} : onCancel}
      size="normal"
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <AlertTriangle size={16} style={{ color: 'var(--warn, #e5c07b)' }} />
          <span>
            {hasNonPopup
              ? tr('Совпадения при импорте пакета', 'Pack Import Conflicts')
              : tr('Совпадение имён попапов', 'Popup Name Conflict')}
          </span>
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
              'Оставить все существующие настройки без изменений и пропустить совпавшие',
              'Keep existing items untouched and skip conflicting entries'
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
              'Заменить существующие совпавшие элементы версией из файла',
              'Overwrite existing conflicting items with the imported file'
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
              'Сохранить оба: существующее не трогается, дубликаты статов автоматически перепривязываются в скопированном попапе',
              'Keep both: existing config stays untouched, copied popups auto-remap duplicate custom stat IDs'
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
          {hasNonPopup
            ? tr(
                `В вашей конфигурации уже есть совпадения (${totalCount}) по имени или ID. Выберите действие перед импортом:`,
                `Your configuration already has ${totalCount} conflicting items by name or ID. Choose how to handle duplicates:`
              )
            : tr(
                `В вашей конфигурации уже есть ${conflicts.length === 1 ? 'попап' : `попапы (${conflicts.length})`} с таким же названием. Выберите действие перед импортом:`,
                `Your configuration already contains ${conflicts.length === 1 ? 'a popup' : `${conflicts.length} popups`} with matching names. Choose how to handle duplicates:`
              )}
        </div>

        <div
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: 8,
            padding: '10px 12px',
            borderRadius: 8,
            background: 'var(--panel-2)',
            border: '1px solid var(--line)',
            maxHeight: 190,
            overflowY: 'auto',
          }}
        >
          {sections.map((sec) => {
            const preview = sec.items.slice(0, 8);
            const extra = Math.max(0, sec.items.length - preview.length);
            return (
              <div key={sec.title} style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                <span className="faint" style={{ fontSize: 11, fontWeight: 650 }}>
                  {sec.title} ({sec.items.length})
                </span>
                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
                  {preview.map((name) => (
                    <span key={name} className="pd-badge gold">
                      {name}
                    </span>
                  ))}
                  {extra > 0 ? <span className="pd-badge">+{extra}</span> : null}
                </div>
              </div>
            );
          })}
        </div>

        <div className="dim" style={{ fontSize: 12, lineHeight: 1.45 }}>
          {tr(
            'Рекомендуется «Создать копии» — ваши текущие попапы, кастомные статы, сайзинги и алиасы гарантированно сохранятся, а дубликаты статов будут автоматически перепривязаны внутри импортированного попапа.',
            '"Keep Both (Copy)" is recommended — your existing popups, custom stats, sizing buckets, and aliases stay untouched while duplicate custom stats are auto-remapped inside the copied popup.'
          )}
        </div>
      </div>
    </Modal>
  );
};
