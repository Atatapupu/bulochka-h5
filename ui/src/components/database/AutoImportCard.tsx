import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  FolderOpen,
  FolderSearch,
  Pencil,
  Plus,
  RefreshCw,
  Trash2,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  AutoImportFolderConfig,
  AutoImportStatusResponse,
  DatabaseInfo,
  DetectedRoomFolderDto,
} from '../../api/types';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import { useI18n } from '../../i18n';
import { cleanPath, fileBasename, fmtDateCompact, fmtInt } from '../../utils/format';

function localizeSkippedReason(
  reason: string | null | undefined,
  tr: (ru: string, en: string) => string
): string {
  const r = (reason ?? '').trim();
  if (!r) return tr('Нет активных папок для проверки', 'No active folders to scan');
  const low = r.toLowerCase();
  if (low.includes('already_scanning') || low.includes('scan in progress') || low.includes('already running')) {
    return tr('Сканирование папок уже выполняется', 'Folder scan is already running');
  }
  if (low.includes('import') && (low.includes('busy') || low.includes('running'))) {
    return tr('Идёт ручной импорт — автоимпорт подождёт завершения', 'Manual import is running — auto-import will wait');
  }
  if (low.includes('compact')) {
    return tr('Идёт компакция базы — автоимпорт подождёт завершения', 'Database compaction is running — auto-import will wait');
  }
  if (low.includes('no_enabled') || low.includes('no active folder') || low.includes('no_folder') || low.includes('no folders')) {
    return tr('Нет включённых папок для проверки', 'No enabled watch folders to scan');
  }
  if (low.includes('no_active_db') || low.includes('no database') || low.includes('no_db')) {
    return tr('Сначала откройте или создайте активную базу данных', 'Open or create an active database first');
  }
  if (low.includes('disabled') || low.includes('paused')) {
    return tr('Автоимпорт выключен', 'Auto-import is disabled');
  }
  return r;
}

interface AutoImportCardProps {
  visible?: boolean;
  activeDbPath: string | null;
  databases: DatabaseInfo[];
  heroNickPresets: string[];
  defaultHeroNick: string;
  onAutoImported: () => Promise<void>;
  onAutoImportEnabledChanged?: (enabled: boolean) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const AutoImportCard: React.FC<AutoImportCardProps> = ({
  visible = true,
  activeDbPath,
  databases,
  heroNickPresets,
  defaultHeroNick,
  onAutoImported,
  onAutoImportEnabledChanged,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [data, setData] = useState<AutoImportStatusResponse | null>(null);
  const [scanningNow, setScanningNow] = useState(false);
  const [discovering, setDiscovering] = useState(false);
  const [detected, setDetected] = useState<DetectedRoomFolderDto[] | null>(null);

  // Add / Edit watch folder modal
  const [modalOpen, setModalOpen] = useState(false);
  const [editId, setEditId] = useState<string | null>(null);
  const [formEnabled, setFormEnabled] = useState(true);
  const [formPath, setFormPath] = useState('');
  const [formLabel, setFormLabel] = useState('');
  const [formTargetDb, setFormTargetDb] = useState<string>('');
  const [formStoreRaw, setFormStoreRaw] = useState(true);
  const [formRenameHeroOn, setFormRenameHeroOn] = useState(false);
  const [formRenameHeroNick, setFormRenameHeroNick] = useState('');
  const [savingFolder, setSavingFolder] = useState(false);
  const [confirmDeleteFolder, setConfirmDeleteFolder] = useState<AutoImportFolderConfig | null>(null);
  const [deletingFolder, setDeletingFolder] = useState(false);

  const lastRevRef = useRef<number | null>(null);
  const prevVisibleRef = useRef<boolean>(visible);
  const onAutoImportedRef = useRef(onAutoImported);
  onAutoImportedRef.current = onAutoImported;
  const onAutoImportEnabledChangedRef = useRef(onAutoImportEnabledChanged);
  onAutoImportEnabledChangedRef.current = onAutoImportEnabledChanged;

  const loadStatus = useCallback(
    async (notifyOnNewHands = false) => {
      try {
        const res = await api.getAutoImportStatus();
        setData(res);
        onAutoImportEnabledChangedRef.current?.(Boolean(res.config.enabled));
        const rev = res.status.revision;
        if (lastRevRef.current != null && rev > lastRevRef.current && notifyOnNewHands) {
          await onAutoImportedRef.current();
        }
        lastRevRef.current = rev;
      } catch {
        // ignore transient polling error
      }
    },
    []
  );

  useEffect(() => {
    void loadStatus(false);
  }, [loadStatus, activeDbPath]);

  // Refresh & notify when returning to the Databases tab if background auto-import revision advanced
  useEffect(() => {
    if (visible && !prevVisibleRef.current) {
      void loadStatus(true);
    }
    prevVisibleRef.current = visible;
  }, [visible, loadStatus]);

  // Lightweight live poll while Database tab is visible & auto-import enabled
  useEffect(() => {
    if (!visible || !data?.config.enabled) return;
    const id = window.setInterval(() => {
      void loadStatus(true);
    }, 8000);
    return () => window.clearInterval(id);
  }, [visible, data?.config.enabled, loadStatus]);

  const handleToggleMaster = async (enabled: boolean) => {
    try {
      const res = await api.updateAutoImportConfig({ enabled });
      setData(res);
      onAutoImportEnabledChanged?.(Boolean(res.config.enabled));
      onNotify(
        'info',
        enabled
          ? tr('Автоимпорт из папок включён', 'Auto-import watch folders enabled')
          : tr('Автоимпорт из папок на паузе', 'Auto-import watch folders paused')
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка настройки автоимпорта', 'Failed to update auto-import'));
    }
  };

  const handleChangeInterval = async (secs: number) => {
    try {
      const res = await api.updateAutoImportConfig({ poll_interval_secs: secs });
      setData(res);
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка интервала', 'Failed to update interval'));
    }
  };

  const handleScanNow = async () => {
    setScanningNow(true);
    try {
      const res = await api.scanAutoImportNow(true);
      await loadStatus(false);
      if (!res.ran) {
        onNotify('info', localizeSkippedReason(res.skipped_reason, tr));
      } else if (res.hands_inserted > 0 || res.cards_merged > 0) {
        await onAutoImported();
        onNotify(
          'good',
          tr(
            `Автоимпорт: +${fmtInt(res.hands_inserted)} новых рук (файлов: ${res.files_processed})`,
            `Auto-import: +${fmtInt(res.hands_inserted)} new hands (${res.files_processed} files)`
          )
        );
      } else {
        onNotify(
          'info',
          tr('Новых рук в отслеживаемых папках пока нет', 'No new hands found in watched folders')
        );
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка проверки папок', 'Auto-import scan failed'));
    } finally {
      setScanningNow(false);
    }
  };

  const handleDiscover = async () => {
    setDiscovering(true);
    try {
      const res = await api.discoverRoomFolders();
      setDetected(res.detected);
      if (res.detected.length === 0) {
        onNotify(
          'info',
          tr(
            'Стандартные папки румов и H2N3 не найдены — укажите свою папку кнопкой «+ Добавить папку…»',
            'No default room / H2N3 folders detected — add any custom folder via "+ Add Folder…"'
          )
        );
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка поиска папок', 'Folder discovery failed'));
    } finally {
      setDiscovering(false);
    }
  };

  const openAddModal = (prefill?: {
    path?: string;
    label?: string;
    suggestsHeroRename?: boolean;
  }) => {
    setEditId(null);
    setFormEnabled(true);
    setFormPath(prefill?.path ?? '');
    setFormLabel(prefill?.label ?? '');
    setFormTargetDb(activeDbPath ?? '');
    setFormStoreRaw(true);
    const wantHero = Boolean(prefill?.suggestsHeroRename);
    setFormRenameHeroOn(wantHero);
    setFormRenameHeroNick(wantHero ? (defaultHeroNick || heroNickPresets[0] || '') : '');
    setModalOpen(true);
  };

  const openEditModal = (folder: AutoImportFolderConfig) => {
    setEditId(folder.id);
    setFormEnabled(folder.enabled);
    setFormPath(folder.path);
    setFormLabel(folder.label);
    setFormTargetDb(folder.target_db_path ?? '');
    setFormStoreRaw(folder.store_raw_text);
    setFormRenameHeroOn(Boolean(folder.rename_hero_to));
    setFormRenameHeroNick(folder.rename_hero_to ?? '');
    setModalOpen(true);
  };

  const handlePickWatchDir = async () => {
    try {
      const res = await api.pickFolder({
        title: tr('Выбрать папку для автоимпорта рук', 'Select folder to watch for hand histories'),
        initial_dir: formPath || undefined,
      });
      if (!res.cancelled && res.path) {
        const p = cleanPath(res.path);
        setFormPath(p);
        setFormLabel((prev) => (prev.trim() ? prev : fileBasename(p)));
      }
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось открыть выбор папки', 'Folder picker failed'));
    }
  };

  const handleSaveWatchFolder = async (e: React.FormEvent) => {
    e.preventDefault();
    const p = formPath.trim();
    if (!p) return;
    const renameVal = formRenameHeroOn ? formRenameHeroNick.trim() : '';
    if (formRenameHeroOn && !renameVal) {
      onNotify('bad', tr('Укажите ник для замены «Hero» или снимите галочку', 'Enter a nick to replace "Hero" or disable the option'));
      return;
    }
    if (formRenameHeroOn && renameVal.toLowerCase() === 'hero') {
      onNotify(
        'bad',
        tr('Укажите свой реальный ник, отличный от «Hero».', 'Enter your real nickname (different from "Hero").')
      );
      return;
    }
    setSavingFolder(true);
    try {
      const isEditing = editId != null;
      const res = await api.upsertWatchFolder({
        id: editId ?? undefined,
        path: p,
        label: formLabel.trim() || fileBasename(p),
        enabled: isEditing ? formEnabled : true,
        target_db_path: formTargetDb.trim() || null,
        store_raw_text: formStoreRaw,
        rename_hero_to: renameVal || null,
        auto_enable_master: !isEditing,
      });
      setData(res);
      onAutoImportEnabledChanged?.(Boolean(res.config.enabled));
      setModalOpen(false);
      if (detected) {
        // Refresh discovery badges if open
        api.discoverRoomFolders().then((d) => setDetected(d.detected)).catch(() => {});
      }
      onNotify(
        'good',
        isEditing
          ? tr(`Настройки папки «${formLabel.trim() || fileBasename(p)}» сохранены`, `Watch folder "${formLabel.trim() || fileBasename(p)}" updated`)
          : tr(`Папка «${formLabel.trim() || fileBasename(p)}» подключена к автоимпорту`, `Watch folder "${formLabel.trim() || fileBasename(p)}" saved`)
      );
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка сохранения папки', 'Failed to save watch folder'));
    } finally {
      setSavingFolder(false);
    }
  };

  const handleToggleFolder = async (folder: AutoImportFolderConfig) => {
    try {
      const res = await api.upsertWatchFolder({
        id: folder.id,
        path: folder.path,
        label: folder.label,
        enabled: !folder.enabled,
        target_db_path: folder.target_db_path,
        store_raw_text: folder.store_raw_text,
        rename_hero_to: folder.rename_hero_to,
        auto_enable_master: false,
      });
      setData(res);
      onAutoImportEnabledChanged?.(Boolean(res.config.enabled));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка переключения папки', 'Failed to toggle folder'));
    }
  };

  const handleDeleteFolder = (folder: AutoImportFolderConfig) => {
    setConfirmDeleteFolder(folder);
  };

  const executeDeleteFolder = async () => {
    if (!confirmDeleteFolder || deletingFolder) return;
    const folder = confirmDeleteFolder;
    const label = folder.label || fileBasename(folder.path);
    setDeletingFolder(true);
    try {
      const res = await api.deleteWatchFolder(folder.id);
      setData(res);
      setConfirmDeleteFolder(null);
      onAutoImportEnabledChanged?.(Boolean(res.config.enabled));
      if (detected) {
        api.discoverRoomFolders().then((d) => setDetected(d.detected)).catch(() => {});
      }
      onNotify('info', tr(`Папка «${label}» убрана из автоимпорта`, `Removed watch folder "${label}"`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка удаления папки', 'Failed to remove watch folder'));
    } finally {
      setDeletingFolder(false);
    }
  };

  const cfg = data?.config;
  const st = data?.status;
  const folders = cfg?.folders ?? [];

  return (
    <div className="pd-panel" style={{ flex: 'none', minWidth: 0, padding: 13, display: 'grid', gap: 10 }}>
      <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <RefreshCw
            size={15}
            style={{ color: cfg?.enabled ? 'var(--good)' : 'var(--accent)' }}
          />
          <b>{tr('Автоимпорт из папок', 'Folder Auto-Import')}</b>
          <span className={`pd-badge ${st?.scanning ? 'gold' : cfg?.enabled ? 'green' : ''}`} style={{ fontSize: 10.5 }}>
            {st?.scanning
              ? tr('Сканирует…', 'Scanning…')
              : cfg?.enabled
                ? tr(`Активен · ${cfg.poll_interval_secs}с`, `Active · ${cfg.poll_interval_secs}s`)
                : tr('Выключен', 'Off')}
          </span>
          {st && st.session_hands_inserted > 0 ? (
            <span className="pd-badge green" style={{ fontSize: 10.5 }}>
              +{fmtInt(st.session_hands_inserted)} {tr('рук', 'hands')}
            </span>
          ) : null}
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, cursor: 'pointer', color: 'var(--text)' }}>
            <input
              type="checkbox"
              checked={Boolean(cfg?.enabled)}
              onChange={(e) => void handleToggleMaster(e.target.checked)}
            />
            {tr('Включён', 'Enabled')}
          </label>
          <PdSelect
            size="sm"
            ariaLabel={tr('Интервал проверки', 'Poll interval')}
            value={String(cfg?.poll_interval_secs ?? 15)}
            options={[
              { value: '10', label: tr('10 сек', '10 sec') },
              { value: '15', label: tr('15 сек', '15 sec') },
              { value: '30', label: tr('30 сек', '30 sec') },
              { value: '60', label: tr('1 мин', '1 min') },
              { value: '120', label: tr('2 мин', '2 min') },
            ]}
            onChange={(v) => void handleChangeInterval(Number(v) || 15)}
          />
          <button
            type="button"
            className="pd-btn xs"
            disabled={scanningNow || folders.length === 0}
            onClick={() => void handleScanNow()}
            title={tr('Проверить все подключённые папки прямо сейчас', 'Scan all watched folders right now')}
          >
            <RefreshCw size={12} />
            {scanningNow ? tr('Проверка…', 'Scanning…') : tr('Проверить сейчас', 'Scan Now')}
          </button>
          <button
            type="button"
            className="pd-btn xs"
            disabled={discovering}
            onClick={() => void handleDiscover()}
            title={tr('Найти папки румов и H2N3', 'Detect poker room & H2N3 folders')}
          >
            <FolderSearch size={12} />
            {discovering ? tr('Поиск…', 'Scanning…') : tr('Найти папки', 'Detect Folders')}
          </button>
          <button
            type="button"
            className="pd-btn xs gold"
            onClick={() => openAddModal()}
          >
            <Plus size={12} />
            {tr('Добавить папку…', 'Add Folder…')}
          </button>
        </div>
      </div>

      <div className="faint" style={{ fontSize: 12, lineHeight: 1.45 }}>
        {tr(
          'Новые раздачи подгружаются в фоне без дублей; исходные файлы не изменяются.',
          'New hands import in the background without duplicates; source files stay untouched.'
        )}
      </div>

      {/* Auto-Discovered Room & H2N3 Folders */}
      {detected && detected.length > 0 ? (
        <div style={{ display: 'grid', gap: 6, padding: '8px 10px', borderRadius: 9, border: '1px solid var(--accent-border)', background: 'var(--accent-soft)' }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
            <span style={{ fontSize: 12, fontWeight: 600 }}>
              {tr(`Найденные папки на этом ПК (${detected.length})`, `Detected folders on this PC (${detected.length})`)}
            </span>
            <button type="button" className="pd-btn xs ghost" onClick={() => setDetected(null)}>
              {tr('Скрыть', 'Hide')}
            </button>
          </div>
          <div style={{ display: 'grid', gap: 5 }}>
            {detected.map((d) => (
              <div key={d.path} className="ai-discover-chip">
                <div style={{ minWidth: 0, display: 'grid', gap: 2 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                    <b>{d.label}</b>
                    {d.suggests_hero_rename ? (
                      <span className="pd-badge" style={{ fontSize: 10 }}>{tr('Hero → ник', 'Hero → nick')}</span>
                    ) : null}
                  </div>
                  <span className="faint mono" style={{ fontSize: 11, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                    {d.path}
                  </span>
                </div>
                {d.already_added ? (
                  <span className="pd-badge green" style={{ fontSize: 10.5, flex: 'none' }}>
                    {tr('Подключена ✓', 'Added ✓')}
                  </span>
                ) : (
                  <button
                    type="button"
                    className="pd-btn xs gold"
                    style={{ flex: 'none' }}
                    onClick={() =>
                      openAddModal({
                        path: d.path,
                        label: d.label,
                        suggestsHeroRename: d.suggests_hero_rename,
                      })
                    }
                  >
                    <Plus size={11} />
                    {tr('Подключить', 'Watch')}
                  </button>
                )}
              </div>
            ))}
          </div>
        </div>
      ) : null}

      {/* Connected Watch Folders List */}
      {folders.length === 0 ? (
        <div className="faint" style={{ fontSize: 12, padding: '4px 2px' }}>
          {tr(
            'Папок пока нет. Нажмите «Найти папки» или «Добавить папку…».',
            'No watch folders yet. Click "Detect Folders" or "Add Folder…".'
          )}
        </div>
      ) : (
        <div style={{ display: 'grid', gap: 6 }}>
          {folders.map((f) => {
            const fs = st?.folder_stats?.[f.id];
            const missing = fs ? !fs.exists : false;
            return (
              <div key={f.id} className={`ai-watch-row ${f.enabled ? '' : 'disabled'}`}>
                <div style={{ display: 'flex', alignItems: 'flex-start', gap: 8, minWidth: 0, flex: '1 1 280px' }}>
                  <input
                    type="checkbox"
                    style={{ marginTop: 3 }}
                    checked={f.enabled}
                    onChange={() => void handleToggleFolder(f)}
                    title={f.enabled ? tr('Поставить на паузу', 'Pause folder') : tr('Включить папку', 'Enable folder')}
                  />
                  <div style={{ minWidth: 0, display: 'grid', gap: 2 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                      <b style={{ fontSize: 12.5 }}>{f.label || fileBasename(f.path)}</b>
                      <span className="pd-badge" style={{ fontSize: 10 }}>
                        {f.target_db_path
                          ? `→ ${fileBasename(f.target_db_path)}`
                          : tr('→ Любая активная база', '→ Any active DB')}
                      </span>
                      {f.rename_hero_to ? (
                        <span className="pd-badge gold" style={{ fontSize: 10 }}>
                          Hero → {f.rename_hero_to}
                        </span>
                      ) : null}
                      {missing ? (
                        <span className="pd-badge red" style={{ fontSize: 10 }}>
                          {tr('Папка не найдена', 'Folder missing')}
                        </span>
                      ) : null}
                      {fs && fs.hands_inserted > 0 ? (
                        <span className="pd-badge green" style={{ fontSize: 10 }}>
                          +{fmtInt(fs.hands_inserted)} {tr('рук', 'hands')}
                        </span>
                      ) : null}
                    </div>
                    <div className="faint mono" style={{ fontSize: 11, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }} title={f.path}>
                      {f.path}
                    </div>
                    {fs?.last_import_at ? (
                      <div className="faint" style={{ fontSize: 10.5 }}>
                        {tr('Последний импорт:', 'Last import:')} {fmtDateCompact(fs.last_import_at)}
                      </div>
                    ) : null}
                    {fs?.last_error && !missing ? (
                      <div style={{ fontSize: 11, color: 'var(--bad)' }}>{fs.last_error}</div>
                    ) : null}
                    {fs?.notice ? (
                      <div style={{ fontSize: 11, color: 'var(--accent)', maxHeight: 90, overflowY: 'auto' }}>{fs.notice}</div>
                    ) : null}
                  </div>
                </div>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4, flex: 'none' }}>
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    onClick={() => openEditModal(f)}
                    title={tr('Настроить папку', 'Edit watch folder')}
                    aria-label={tr(`Настроить ${f.label}`, `Edit ${f.label}`)}
                  >
                    <Pencil size={12} />
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost-danger icon-only"
                    onClick={() => void handleDeleteFolder(f)}
                    title={tr('Убрать из автоимпорта', 'Remove watch folder')}
                    aria-label={tr(`Удалить ${f.label}`, `Remove ${f.label}`)}
                  >
                    <Trash2 size={12} />
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {/* Add / Edit Watch Folder Modal */}
      <Modal
        open={modalOpen}
        onClose={() => !savingFolder && setModalOpen(false)}
        title={
          editId
            ? tr('Настройка папки автоимпорта', 'Edit Auto-Import Folder')
            : tr('Добавить папку автоимпорта', 'Add Auto-Import Folder')
        }
      >
        <form onSubmit={(e) => void handleSaveWatchFolder(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Папка с раздачами', 'Hand history folder')}</span>
            <div style={{ display: 'flex', gap: 6 }}>
              <input
                className="pd-input mono"
                style={{ flex: '1 1 0', minWidth: 0, fontSize: 12 }}
                required
                value={formPath}
                onChange={(e) => setFormPath(e.target.value)}
                placeholder="C:\Poker\HandHistory"
              />
              <button type="button" className="pd-btn sm" onClick={() => void handlePickWatchDir()}>
                <FolderOpen size={13} />
                {tr('Обзор…', 'Browse…')}
              </button>
            </div>
          </label>

          <label className="pots-field-col">
            <span>{tr('Название', 'Label')}</span>
            <input
              className="pd-input"
              value={formLabel}
              onChange={(e) => setFormLabel(e.target.value)}
              placeholder={tr('Например: GG + CoinPoker (оригиналы)', 'e.g. GG + CoinPoker Originals')}
            />
          </label>

          <label className="pots-field-col">
            <span>{tr('В какую базу загружать', 'Target database')}</span>
            <PdSelect
              fullWidth
              size="sm"
              ariaLabel={tr('Целевая база автоимпорта', 'Auto-import target DB')}
              value={formTargetDb}
              options={[
                { value: '', label: tr('Любая активная база', 'Any active database') },
                ...databases.map((d) => ({
                  value: d.path,
                  label: `${d.name}${d.is_active ? tr(' (активная)', ' (active)') : ''}`,
                })),
              ]}
              onChange={(val) => setFormTargetDb(val)}
            />
          </label>

          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12.5, cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={formRenameHeroOn}
              onChange={(e) => {
                setFormRenameHeroOn(e.target.checked);
                if (e.target.checked && !formRenameHeroNick.trim()) {
                  setFormRenameHeroNick(defaultHeroNick || heroNickPresets[0] || '');
                }
              }}
            />
            {tr(
              'Заменять «Hero» на мой ник',
              'Replace "Hero" with my nick'
            )}
          </label>

          {formRenameHeroOn ? (
            <div style={{ display: 'grid', gap: 6, padding: '8px 10px', borderRadius: 8, border: '1px solid var(--accent-border)', background: 'var(--accent-soft)' }}>
              <input
                className="pd-input"
                value={formRenameHeroNick}
                onChange={(e) => setFormRenameHeroNick(e.target.value)}
                placeholder={tr('Ваш ник, например Hero123', 'Your nick, e.g. Hero123')}
              />
              {heroNickPresets.length > 0 ? (
                <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
                  {heroNickPresets.map((n) => (
                    <button
                      key={n}
                      type="button"
                      className={`pd-btn xs ${formRenameHeroNick === n ? 'active' : ''}`}
                      onClick={() => setFormRenameHeroNick(n)}
                    >
                      {n}
                    </button>
                  ))}
                </div>
              ) : null}
            </div>
          ) : null}

          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12, color: 'var(--dim)', cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={formStoreRaw}
              onChange={(e) => setFormStoreRaw(e.target.checked)}
            />
            {tr('Хранить копию исходного текста раздач (.txt)', 'Store raw hand history text copy (.txt)')}
          </label>

          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={savingFolder} onClick={() => setModalOpen(false)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button type="submit" className="pd-btn gold" disabled={savingFolder || !formPath.trim()}>
              {savingFolder ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>

      <Modal
        open={confirmDeleteFolder != null}
        onClose={() => !deletingFolder && setConfirmDeleteFolder(null)}
        title={
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <AlertTriangle size={16} style={{ color: 'var(--a-allin)' }} />
            <span>{tr('Убрать папку из автоимпорта?', 'Remove watch folder?')}</span>
          </span>
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm ghost"
              disabled={deletingFolder}
              onClick={() => setConfirmDeleteFolder(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm danger"
              disabled={deletingFolder}
              onClick={() => void executeDeleteFolder()}
            >
              {deletingFolder ? tr('Удаляю…', 'Removing…') : tr('Убрать', 'Remove')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {confirmDeleteFolder
            ? tr(
                `Убрать папку «${confirmDeleteFolder.label || fileBasename(confirmDeleteFolder.path)}» из автоимпорта? Файлы раздач на диске останутся нетронутыми.`,
                `Remove watch folder "${confirmDeleteFolder.label || fileBasename(confirmDeleteFolder.path)}" from auto-import? Hand history files on disk will not be deleted.`
              )
            : null}
        </p>
      </Modal>
    </div>
  );
};
