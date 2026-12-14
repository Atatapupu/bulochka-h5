import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Download, FolderOpen, FolderSearch, Lock, Search } from 'lucide-react';
import { api } from '../../api/client';
import type { H2nScanResponse, PopupConflictPolicy } from '../../api/types';
import { useI18n } from '../../i18n';
import { cleanPath, fmtInt } from '../../utils/format';
import { getUiPref, setUiPref } from '../../utils/uiPrefs';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';

interface H2nImportModalProps {
  open: boolean;
  defaultConfigPath?: string;
  existingPopupNames?: string[];
  onChangeH2nConfigPath?: (next: string) => void;
  autoScan?: boolean;
  onClose: () => void;
  onImported: (firstPopupId?: number) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function normalizeH2nScanPath(p: string): string {
  return cleanPath(p).trim().replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
}

export const H2nImportModal: React.FC<H2nImportModalProps> = ({
  open,
  defaultConfigPath = '',
  existingPopupNames,
  onChangeH2nConfigPath,
  autoScan = false,
  onClose,
  onImported,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [configPath, setConfigPath] = useState(defaultConfigPath);
  const [scannedPath, setScannedPath] = useState('');
  const [popupStudioPath, setPopupStudioPath] = useState('');
  const [scanResult, setScanResult] = useState<H2nScanResponse | null>(null);
  const [scanning, setScanning] = useState(false);
  const [importing, setImporting] = useState(false);
  const [includeHuds, setIncludeHuds] = useState(false);
  const [search, setSearch] = useState('');
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [conflictPolicy, setConflictPolicy] = useState<PopupConflictPolicy>(() =>
    getUiPref<PopupConflictPolicy>('h2n5:h2n-import-conflict-policy', 'rename')
  );
  const [fallbackPopupNames, setFallbackPopupNames] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const autoScannedRef = useRef(false);
  const scanSeqRef = useRef(0);

  useEffect(() => {
    if (!open || existingPopupNames !== undefined) return;
    api
      .listPopups()
      .then((res) => setFallbackPopupNames(res.popups.map((p) => p.name)))
      .catch(() => {
        /* ignore optional prefill */
      });
  }, [open, existingPopupNames]);

  const existingNameSet = useMemo(() => {
    const src = existingPopupNames ?? fallbackPopupNames;
    return new Set(src.map((n) => n.trim()).filter(Boolean));
  }, [existingPopupNames, fallbackPopupNames]);

  const selectedConflictsCount = useMemo(() => {
    let n = 0;
    selected.forEach((name) => {
      if (existingNameSet.has(name.trim())) n += 1;
    });
    return n;
  }, [selected, existingNameSet]);

  const invalidateScanState = useCallback(() => {
    scanSeqRef.current += 1;
    setScanResult(null);
    setScannedPath('');
    setSelected(new Set());
    setError(null);
    setScanning(false);
  }, []);

  useEffect(() => {
    if (normalizeH2nScanPath(defaultConfigPath) !== normalizeH2nScanPath(configPath)) {
      invalidateScanState();
    }
    setConfigPath(defaultConfigPath);
    // Sync only when external prop changes
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [defaultConfigPath]);

  const handleScan = useCallback(
    async (pathOverride?: string) => {
      const seq = ++scanSeqRef.current;
      setScanning(true);
      setError(null);
      try {
        const target = (pathOverride ?? configPath).trim() || undefined;
        const res = await api.scanH2nConfig(target);
        if (seq !== scanSeqRef.current) return;
        setScanResult(res);
        setScannedPath(normalizeH2nScanPath(target ?? res.config_path));
        setSelected(new Set());
        if (target && onChangeH2nConfigPath && target !== defaultConfigPath.trim()) {
          onChangeH2nConfigPath(target);
        }
        onNotify(
          'good',
          tr(
            `Просканировано за ${Math.round(res.scan_ms)} мс: ${res.stats.popup_profiles} попапов, ${res.stats.hud_profiles} HUD`,
            `Scanned in ${Math.round(res.scan_ms)} ms: ${res.stats.popup_profiles} popups, ${res.stats.hud_profiles} HUDs`
          )
        );
      } catch (err: unknown) {
        if (seq !== scanSeqRef.current) return;
        setScanResult(null);
        setScannedPath('');
        setSelected(new Set());
        setError(err instanceof Error ? err.message : tr('Ошибка сканирования Config', 'Failed to scan Config folder'));
      } finally {
        if (seq === scanSeqRef.current) setScanning(false);
      }
    },
    [configPath, defaultConfigPath, onChangeH2nConfigPath, onNotify, tr]
  );

  useEffect(() => {
    if (!open) {
      scanSeqRef.current += 1;
      autoScannedRef.current = false;
      setScanning(false);
      return;
    }
    if (!autoScannedRef.current && autoScan && defaultConfigPath.trim() && !scanResult && !scanning) {
      autoScannedRef.current = true;
      void handleScan(defaultConfigPath);
    }
  }, [open, autoScan, scanResult, scanning, defaultConfigPath, handleScan]);

  const visibleItems = useMemo(() => {
    if (!scanResult) return [];
    const list = includeHuds ? [...scanResult.popups, ...scanResult.huds] : scanResult.popups;
    const q = search.trim().toLowerCase();
    if (!q) return list;
    return list.filter(
      (p) =>
        p.name.toLowerCase().includes(q) ||
        (p.pack_name ?? '').toLowerCase().includes(q)
    );
  }, [scanResult, includeHuds, search]);

  const toggleItem = (name: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  };

  const normalizedConfigPath = normalizeH2nScanPath(configPath);
  const hasScannedCurrentPath =
    scanResult != null && scannedPath !== '' && scannedPath === normalizedConfigPath;

  const handleImportSelected = async () => {
    const usingJsonProject = Boolean(popupStudioPath.trim());
    if (!usingJsonProject && (selected.size === 0 || !hasScannedCurrentPath)) return;
    setImporting(true);
    setError(null);
    try {
      const res = await api.importH2nPopups({
        config_path: popupStudioPath.trim() ? null : configPath.trim(),
        names: Array.from(selected),
        include_huds: includeHuds,
        popupstudio_project_path: popupStudioPath.trim() || null,
        popup_conflict_policy: conflictPolicy,
      });
      const skippedCount = res.skipped?.length ?? 0;
      const skippedNote =
        skippedCount > 0 ? tr(`, пропущено: ${skippedCount}`, `, skipped: ${skippedCount}`) : '';
      if (res.errors.length > 0) {
        onNotify(
          'bad',
          tr(
            `Подключено ${res.imported.length}${skippedNote}, ошибок: ${res.errors.length}`,
            `Imported ${res.imported.length}${skippedNote}, errors: ${res.errors.length}`
          )
        );
      } else {
        onNotify(
          'good',
          tr(
            `Подключено попапов: ${res.imported.length}${skippedNote}`,
            `Imported popups: ${res.imported.length}${skippedNote}`
          )
        );
      }
      if (res.imported.length > 0 || skippedCount > 0) {
        onImported(res.imported[0]?.popup_id);
      }
      onClose();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : tr('Ошибка подключения попапов', 'Failed to import popups'));
    } finally {
      setImporting(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="wide"
      title={tr('Подключить попапы', 'Import Popups')}
      footer={
        <>
          <span className="dim" style={{ marginRight: 'auto', fontSize: 12.5 }}>
            {tr('Выбрано:', 'Selected:')} <b>{selected.size}</b>
          </span>
          <button type="button" className="pd-btn" onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn gold"
            disabled={importing || (!popupStudioPath.trim() && (selected.size === 0 || !hasScannedCurrentPath))}
            onClick={() => void handleImportSelected()}
          >
            <Download size={14} />
            {importing ? tr('Подключение...', 'Importing...') : tr('Подключить выбранные', 'Import Selected')}
          </button>
        </>
      }
    >
      <div className="form-grid">
        <div className="form-row">
          <label htmlFor="h2n-config-path">
            {tr('Папка Hand2Note 3 Config', 'Hand2Note 3 Config folder')}
          </label>
          <div className="form-inline">
            <input
              id="h2n-config-path"
              className="pd-input mono"
              style={{ flex: '1 1 280px', fontSize: 12.5 }}
              value={configPath}
              onChange={(e) => {
                const next = e.target.value;
                invalidateScanState();
                setConfigPath(next);
                onChangeH2nConfigPath?.(next);
              }}
              placeholder={tr('Укажите папку Hand2Note 3 Config...', 'Choose Hand2Note 3 Config folder...')}
            />
            <button
              type="button"
              className="pd-btn"
              onClick={async () => {
                try {
                  const res = await api.pickFolder({
                    title: tr('Выбрать папку Hand2Note 3 Config', 'Select Hand2Note 3 Config Folder'),
                    initial_dir: configPath.trim() || undefined,
                  });
                  if (!res.cancelled && res.path) {
                    const picked = cleanPath(res.path);
                    invalidateScanState();
                    setConfigPath(picked);
                    onChangeH2nConfigPath?.(picked);
                    void handleScan(picked);
                  }
                } catch (err: unknown) {
                  setError(err instanceof Error ? err.message : tr('Ошибка выбора папки', 'Failed to pick folder'));
                }
              }}
            >
              <FolderOpen size={14} />
              {tr('Папка…', 'Browse…')}
            </button>
            <button
              type="button"
              className="pd-btn gold"
              disabled={scanning || !configPath.trim()}
              onClick={() => void handleScan()}
            >
              <FolderSearch size={14} />
              {scanning ? tr('Сканирование...', 'Scanning...') : tr('Сканировать', 'Scan')}
            </button>
          </div>
        </div>

        <div className="form-row">
          <label htmlFor="ps-project-path">
            {tr('JSON-проект (project.json)', 'Popup JSON (project.json)')}
          </label>
          <div className="form-inline">
            <input
              id="ps-project-path"
              className="pd-input mono"
              style={{ flex: '1 1 280px', fontSize: 12.5 }}
              value={popupStudioPath}
              onChange={(e) => setPopupStudioPath(e.target.value)}
              placeholder={tr('Путь к файлу project.json...', 'Path to project.json...')}
            />
            <button
              type="button"
              className="pd-btn"
              onClick={async () => {
                try {
                  const res = await api.pickFiles({
                    title: tr('Выбрать JSON-проект попапа', 'Select popup JSON project'),
                    multiple: false,
                    filters: [{ name: 'Popup JSON', extensions: ['json'] }],
                  });
                  if (!res.cancelled && res.paths.length > 0) {
                    setPopupStudioPath(cleanPath(res.paths[0]));
                  }
                } catch (err: unknown) {
                  setError(err instanceof Error ? err.message : tr('Ошибка выбора файла', 'Failed to pick file'));
                }
              }}
            >
              <FolderOpen size={14} />
              {tr('Файл…', 'File…')}
            </button>
          </div>
        </div>

        {error ? (
          <div style={{ color: 'var(--a-allin)', fontSize: 13 }}>{error}</div>
        ) : null}

        {scanResult ? (
          <>
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, alignItems: 'center' }}>
              <span className="pd-badge gold">{tr('Попапов:', 'Popups:')} {fmtInt(scanResult.stats.popup_profiles)}</span>
              <span className="pd-badge">HUD: {fmtInt(scanResult.stats.hud_profiles)}</span>
              <span className="pd-badge">{tr('Фильтров:', 'Filters:')} {fmtInt(scanResult.stats.unique_filters)}</span>
              <span className="pd-badge">{tr('Выражений:', 'Expressions:')} {fmtInt(scanResult.stats.unique_expressions)}</span>
              <span className="dim" style={{ fontSize: 12, marginLeft: 'auto' }}>
                {Math.round(scanResult.scan_ms)} {tr('мс', 'ms')} · {tr('ошибок:', 'errors:')} {scanResult.stats.failures}
              </span>
            </div>

            <div className="form-inline">
              <div style={{ position: 'relative', flex: '1 1 220px', display: 'flex', alignItems: 'center' }}>
                <Search size={14} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
                <input
                  className="pd-input"
                  style={{ width: '100%', paddingLeft: 30 }}
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                  placeholder={tr('Поиск попапа по названию или паку...', 'Search popup by name or pack...')}
                />
              </div>
              <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12.5, color: 'var(--dim)', cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={includeHuds}
                  onChange={(e) => setIncludeHuds(e.target.checked)}
                />
                {tr('Показать HUD', 'Show HUDs')} ({scanResult.huds.length})
              </label>
              <button
                type="button"
                className="pd-btn sm"
                onClick={() => setSelected(new Set(visibleItems.map((i) => i.name)))}
              >
                {tr('Выбрать все', 'Select All')}
              </button>
              <button
                type="button"
                className="pd-btn sm ghost"
                onClick={() => setSelected(new Set())}
              >
                {tr('Снять', 'Clear')}
              </button>
            </div>

            <div className="form-inline" style={{ justifyContent: 'space-between', fontSize: 12.5 }}>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <label htmlFor="h2n-conflict-policy" className="dim">
                  {tr('При совпадении имени:', 'On name conflict:')}
                </label>
                <PdSelect
                  id="h2n-conflict-policy"
                  size="sm"
                  style={{ width: 'auto', minWidth: 205 }}
                  ariaLabel={tr('При совпадении имени', 'On name conflict')}
                  value={conflictPolicy}
                  options={[
                    { value: 'rename', label: tr('Создать копии с номером (2)', 'Keep both — suffix (2)') },
                    { value: 'overwrite', label: tr('Обновить существующие', 'Overwrite existing') },
                    { value: 'skip', label: tr('Пропустить совпавшие', 'Skip existing') },
                  ]}
                  onChange={(val) => {
                    const next = val as PopupConflictPolicy;
                    setConflictPolicy(next);
                    setUiPref('h2n5:h2n-import-conflict-policy', next);
                  }}
                />
              </div>
              {selectedConflictsCount > 0 ? (
                <span className="pd-badge gold">
                  {tr(`Совпадений в выбранном: ${selectedConflictsCount}`, `Selected conflicts: ${selectedConflictsCount}`)}
                </span>
              ) : null}
            </div>

            <div
              className="pd-table-wrap"
              style={{
                maxHeight: 340,
                border: '1px solid var(--line)',
                borderRadius: 10,
              }}
            >
              <table className="pd-table">
                <thead>
                  <tr>
                    <th style={{ width: 34 }} />
                    <th>{tr('Название', 'Name')}</th>
                    <th>{tr('Пак', 'Pack')}</th>
                    <th className="num">{tr('Вкладок', 'Tabs')}</th>
                    <th>{tr('Тип', 'Type')}</th>
                  </tr>
                </thead>
                <tbody>
                  {(() => {
                    const itemNameCounts = new Map<string, number>();
                    for (const it of visibleItems) {
                      const k = it.name.trim().toLowerCase();
                      itemNameCounts.set(k, (itemNameCounts.get(k) ?? 0) + 1);
                    }
                    return visibleItems.map((item) => {
                      const isChecked = selected.has(item.name);
                      const isDupName = (itemNameCounts.get(item.name.trim().toLowerCase()) ?? 0) > 1;
                      return (
                        <tr
                          key={`${item.is_hud ? 'h' : 'p'}-${item.id}-${item.name}`}
                          className={`clickable ${isChecked ? 'selected' : ''}`}
                          onClick={() => toggleItem(item.name)}
                        >
                          <td>
                            <input
                              type="checkbox"
                              checked={isChecked}
                              onChange={() => toggleItem(item.name)}
                              onClick={(e) => e.stopPropagation()}
                            />
                          </td>
                          <td style={{ fontWeight: 600 }}>
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              {item.was_encrypted ? (
                                <Lock size={12} style={{ color: 'var(--accent)' }} />
                              ) : null}
                              <span>{item.name}</span>
                              {isDupName ? (
                                <span className="faint mono" style={{ fontSize: 10.5 }}>
                                  {item.pack_name ? `${item.pack_name} · #${item.id}` : `#${item.id}`}
                                </span>
                              ) : null}
                              {existingNameSet.has(item.name.trim()) ? (
                                <span className="pd-badge" title={tr('Одноимённый попап уже установлен локально', 'A popup with this name already exists locally')}>
                                  {tr('уже есть', 'exists')}
                                </span>
                              ) : null}
                            </span>
                          </td>
                          <td className="dim">{item.pack_name || '--'}</td>
                          <td className="num">{fmtInt(item.page_count)}</td>
                          <td>
                            <span className={`pd-badge ${item.is_hud ? 'blue' : 'gold'}`}>
                              {item.is_hud ? 'HUD' : 'Popup'}
                            </span>
                          </td>
                        </tr>
                      );
                    });
                  })()}
                  {visibleItems.length === 0 ? (
                    <tr>
                      <td colSpan={5} className="dim" style={{ textAlign: 'center', padding: 18 }}>
                        {tr(`Ничего не найдено по запросу «${search}»`, `Nothing matched "${search}"`)}
                      </td>
                    </tr>
                  ) : null}
                </tbody>
              </table>
            </div>
          </>
        ) : (
          <div className="pd-empty" style={{ border: '1px dashed var(--line-2)', borderRadius: 10 }}>
            {tr(
              'Выберите папку и нажмите «Сканировать».',
              'Choose a folder and click Scan.'
            )}
          </div>
        )}
      </div>
    </Modal>
  );
};
