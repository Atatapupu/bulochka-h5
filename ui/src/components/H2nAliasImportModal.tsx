import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Download, FolderOpen, FolderSearch, Search } from 'lucide-react';
import { api } from '../api/client';
import type { H2nScanAliasSummary } from '../api/types';
import { useI18n } from '../i18n';
import { cleanPath, fmtInt } from '../utils/format';
import { Modal } from './Modal';

interface H2nAliasImportModalProps {
  open: boolean;
  onClose: () => void;
  h2nConfigPath?: string;
  onChangeH2nConfigPath?: (next: string) => void;
  onImported?: () => Promise<void> | void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const H2nAliasImportModal: React.FC<H2nAliasImportModalProps> = ({
  open,
  onClose,
  h2nConfigPath = '',
  onChangeH2nConfigPath,
  onImported,
  onNotify,
}) => {
  const { tr } = useI18n();
  const [configPath, setConfigPath] = useState(h2nConfigPath);
  const [aliases, setAliases] = useState<H2nScanAliasSummary[] | null>(null);
  const [scanning, setScanning] = useState(false);
  const [importing, setImporting] = useState(false);
  const [search, setSearch] = useState('');
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [error, setError] = useState<string | null>(null);
  const autoScannedRef = useRef(false);
  const lastClickedIdxRef = useRef<number | null>(null);

  useEffect(() => {
    setConfigPath(h2nConfigPath);
  }, [h2nConfigPath]);

  const handleScan = useCallback(
    async (pathOverride?: string) => {
      const target = (pathOverride ?? configPath).trim();
      if (!target) return;
      setScanning(true);
      setError(null);
      try {
        const res = await api.scanH2nConfig(target);
        const list = res.aliases ?? [];
        setAliases(list);
        setSelected(new Set(list.map((a) => a.name)));
        lastClickedIdxRef.current = null;
        if (onChangeH2nConfigPath && target !== h2nConfigPath.trim()) {
          onChangeH2nConfigPath(target);
        }
      } catch (err: unknown) {
        setError(
          err instanceof Error
            ? err.message
            : tr('Ошибка сканирования Config H2N3', 'Failed to scan H2N3 Config')
        );
      } finally {
        setScanning(false);
      }
    },
    [configPath, h2nConfigPath, onChangeH2nConfigPath, tr]
  );

  useEffect(() => {
    if (!open) {
      autoScannedRef.current = false;
      return;
    }
    if (!autoScannedRef.current && configPath.trim()) {
      autoScannedRef.current = true;
      void handleScan(configPath);
    }
  }, [open, configPath, handleScan]);

  const filtered = useMemo(() => {
    if (!aliases) return [];
    const q = search.trim().toLowerCase();
    if (!q) return aliases;
    return aliases.filter((a) => a.name.toLowerCase().includes(q));
  }, [aliases, search]);

  const toggleRow = (idx: number, name: string, shiftKey: boolean) => {
    setSelected((prev) => {
      const next = new Set(prev);
      const wantAdd = !prev.has(name);
      if (shiftKey && lastClickedIdxRef.current != null && filtered.length > 0) {
        const lo = Math.max(0, Math.min(lastClickedIdxRef.current, idx));
        const hi = Math.min(filtered.length - 1, Math.max(lastClickedIdxRef.current, idx));
        for (let i = lo; i <= hi; i += 1) {
          if (wantAdd) next.add(filtered[i].name);
          else next.delete(filtered[i].name);
        }
      } else {
        if (wantAdd) next.add(name);
        else next.delete(name);
      }
      return next;
    });
    lastClickedIdxRef.current = idx;
  };

  const handleImportSelected = async () => {
    if (selected.size === 0 || !configPath.trim()) return;
    setImporting(true);
    setError(null);
    try {
      const names = Array.from(selected);
      const res = await api.importH2nAliases(configPath.trim(), names);
      onNotify(
        'good',
        tr(
          `Импортировано алиасов: ${res.imported} (связей игроков: ${res.total_member_links})`,
          `Imported aliases: ${res.imported} (${res.total_member_links} player links)`
        )
      );
      await onImported?.();
      onClose();
    } catch (err: unknown) {
      const msg =
        err instanceof Error
          ? err.message
          : tr('Не удалось импортировать алиасы H2N3', 'Failed to import H2N3 aliases');
      setError(msg);
      onNotify('bad', msg);
    } finally {
      setImporting(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="wide"
      title={tr('Импорт .alias из Hand2Note 3', 'Import .alias from Hand2Note 3')}
      footer={
        <>
          <span className="dim" style={{ marginRight: 'auto', fontSize: 12.5 }}>
            {tr('Выбрано:', 'Selected:')} <b>{fmtInt(selected.size)}</b>
          </span>
          <button type="button" className="pd-btn" onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn gold"
            disabled={importing || selected.size === 0 || !configPath.trim()}
            onClick={() => void handleImportSelected()}
          >
            <Download size={14} />
            {importing
              ? tr('Импорт…', 'Importing…')
              : tr(`Импортировать выбранные (${selected.size})`, `Import Selected (${selected.size})`)}
          </button>
        </>
      }
    >
      <div className="form-grid">
        <div className="form-row">
          <label htmlFor="h2n-alias-config-path">
            {tr('Папка Hand2Note 3 Config', 'Hand2Note 3 Config folder')}
          </label>
          <div className="form-inline">
            <input
              id="h2n-alias-config-path"
              className="pd-input mono"
              style={{ flex: '1 1 240px', fontSize: 12.5 }}
              value={configPath}
              onChange={(e) => {
                setConfigPath(e.target.value);
                onChangeH2nConfigPath?.(e.target.value);
              }}
              placeholder={tr('C:\\Program Files\\Hand2Note\\Config', 'C:\\Program Files\\Hand2Note\\Config')}
            />
            <button
              type="button"
              className="pd-btn"
              onClick={async () => {
                try {
                  const res = await api.pickFolder({
                    title: tr('Выбрать папку Hand2Note 3 Config', 'Select Hand2Note 3 Config folder'),
                    initial_dir: configPath.trim() || undefined,
                  });
                  if (!res.cancelled && res.path) {
                    const picked = cleanPath(res.path);
                    setConfigPath(picked);
                    onChangeH2nConfigPath?.(picked);
                    void handleScan(picked);
                  }
                } catch (err: unknown) {
                  setError(
                    err instanceof Error
                      ? err.message
                      : tr('Ошибка выбора папки', 'Failed to pick folder')
                  );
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
              {scanning ? tr('Поиск…', 'Scanning…') : tr('Найти', 'Scan')}
            </button>
          </div>
        </div>

        {error ? (
          <div style={{ color: 'var(--a-allin)', fontSize: 12.5 }}>{error}</div>
        ) : null}

        {aliases ? (
          <>
            <div className="form-inline" style={{ justifyContent: 'space-between' }}>
              <div style={{ position: 'relative', flex: '1 1 200px', display: 'flex', alignItems: 'center' }}>
                <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)' }} />
                <input
                  className="pd-input"
                  style={{ width: '100%', paddingLeft: 28 }}
                  value={search}
                  onChange={(e) => {
                    setSearch(e.target.value);
                    lastClickedIdxRef.current = null;
                  }}
                  placeholder={tr('Фильтр по названию…', 'Filter aliases…')}
                />
              </div>
              <div style={{ display: 'inline-flex', gap: 6 }}>
                <button
                  type="button"
                  className="pd-btn xs"
                  disabled={filtered.length === 0}
                  onClick={() =>
                    setSelected((prev) => {
                      const next = new Set(prev);
                      for (const a of filtered) next.add(a.name);
                      return next;
                    })
                  }
                >
                  {tr('Выбрать все', 'Select All')}
                </button>
                <button
                  type="button"
                  className="pd-btn xs ghost"
                  disabled={selected.size === 0}
                  onClick={() => setSelected(new Set())}
                >
                  {tr('Сбросить', 'Clear')}
                </button>
              </div>
            </div>

            {filtered.length === 0 ? (
              <div className="pd-empty">
                {aliases.length === 0
                  ? tr('В выбранной папке файлы .alias не найдены.', 'No .alias files found in this folder.')
                  : tr('Ни один алиас не подходит под фильтр.', 'No aliases match the search.')}
              </div>
            ) : (
              <div
                style={{
                  display: 'grid',
                  gap: 4,
                  maxHeight: 340,
                  overflowY: 'auto',
                  border: '1px solid var(--line)',
                  borderRadius: 8,
                  padding: 6,
                }}
              >
                {filtered.map((a, idx) => {
                  const isChecked = selected.has(a.name);
                  return (
                    <div
                      key={`${a.id}:${a.name}`}
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: 10,
                        padding: '6px 8px',
                        borderRadius: 6,
                        cursor: 'pointer',
                        background: isChecked ? 'var(--accent-bg)' : 'var(--surface-sub)',
                        border: isChecked
                          ? '1px solid var(--accent-border)'
                          : '1px solid var(--line)',
                      }}
                      onClick={(e) => {
                        if (e.target instanceof HTMLInputElement) return;
                        toggleRow(idx, a.name, e.shiftKey);
                      }}
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
                        <input
                          type="checkbox"
                          checked={isChecked}
                          aria-label={a.name}
                          onClick={(e) => {
                            e.stopPropagation();
                            toggleRow(idx, a.name, e.shiftKey);
                          }}
                          onChange={() => {}}
                        />
                        <b
                          style={{
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {a.name}
                        </b>
                      </span>
                      <span className="pd-badge num">
                        {fmtInt(a.player_count)} {tr('игр.', 'players')}
                      </span>
                    </div>
                  );
                })}
              </div>
            )}
          </>
        ) : (
          <div className="pd-empty">
            {tr(
              'Нажмите «Найти», чтобы просмотреть доступные .alias перед импортом.',
              'Click Scan to preview available .alias files before importing.'
            )}
          </div>
        )}
      </div>
    </Modal>
  );
};
