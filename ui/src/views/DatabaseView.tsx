import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Database,
  FileArchive,
  FolderOpen,
  FolderPlus,
  Layers,
  Plus,
  RotateCcw,
  Search,
  Settings,
  Square,
  Trash2,
  Upload,
  Users,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import type {
  AliasDto,
  CohortCondition,
  CohortDto,
  CompactJobStatus,
  DatabaseInfo,
  ImportJobStatus,
  QuarantineItem,
  StatCatalogItem,
  UploadRecord,
} from '../api/types';
import { useI18n } from '../i18n';
import {
  cleanPath,
  fileBasename,
  fmtBytes,
  fmtDateCompact,
  fmtDurationSec,
  fmtInt,
  formatQuarantineReason,
  gameTypeLabel,
  roomLabel,
} from '../utils/format';
import { AliasEditorModal } from '../components/AliasEditorModal';
import { AliasListPane } from '../components/AliasListPane';
import { CohortListPane } from '../components/CohortListPane';
import { H2nAliasImportModal } from '../components/H2nAliasImportModal';
import type { ActiveSubjectInfo } from '../components/SubjectPickerModal';
import { AutoImportCard } from '../components/database/AutoImportCard';
import { Modal } from '../components/Modal';
import { PdSelect } from '../components/PdSelect';

function formatImportClock(seconds: number): string {
  const elapsed = Math.max(0, Math.floor(Number.isFinite(seconds) ? seconds : 0));
  return [Math.floor(elapsed / 3600), Math.floor(elapsed / 60) % 60, elapsed % 60]
    .map((part) => String(part).padStart(2, '0'))
    .join(':');
}

function parentDirOf(p: string | null | undefined): string {
  const c = cleanPath(p).replace(/[\\/]+$/, '');
  if (!c) return '';
  const idx = Math.max(c.lastIndexOf('\\'), c.lastIndexOf('/'));
  if (idx <= 0) return '';
  return c.slice(0, idx);
}

function joinDbPath(parentDir: string, rawName: string): string {
  const dir = cleanPath(parentDir).trim().replace(/[\\/]+$/, '');
  const cleanName = rawName.trim().replace(/[<>:"/\\|?*]+/g, '');
  if (!dir || !cleanName) return '';
  const folder = cleanName.toLowerCase().endsWith('.pddb') ? cleanName : `${cleanName}.pddb`;
  const sep = dir.includes('/') && !dir.includes('\\') ? '/' : '\\';
  return `${dir}${sep}${folder}`;
}

function shortGameTag(gt: string): string {
  switch (gt.toLowerCase()) {
    case 'nlh':
      return 'NLH';
    case 'plo4':
      return 'PLO4';
    case 'plo5':
      return 'PLO5';
    case 'plo6':
      return 'PLO6';
    case 'short_deck':
      return 'Short';
    default:
      return gameTypeLabel(gt);
  }
}

interface DatabaseViewProps {
  visible?: boolean;
  databases: DatabaseInfo[];
  activeDbPath: string | null;
  h2nConfigPath: string;
  activeImportJob: ImportJobStatus | null;
  startingImport: boolean;
  cancellingImport: boolean;
  onStartImport: (paths: string[], storeRawText: boolean, renameHeroTo?: string | null) => Promise<void>;
  onCancelImport: () => Promise<void>;
  activeCompactJob: CompactJobStatus | null;
  startingCompact: boolean;
  cancellingCompact: boolean;
  onStartCompact: () => Promise<void>;
  onCancelCompact: () => Promise<void>;
  onDismissCompactJob: () => void;
  onChangeH2nConfigPath: (next: string) => void;
  onActivateDatabase?: (path: string) => Promise<void>;
  onAutoImportEnabledChanged?: (enabled: boolean) => void;
  onOpenSettings: () => void;
  onDatabasesChanged: () => Promise<void>;
  onSubjectsChanged: () => Promise<void>;
  subjectsRev?: number;
  catalog?: StatCatalogItem[];
  aliases?: AliasDto[];
  aliasFolders?: string[];
  cohortFolders?: string[];
  onDetachSubject?: (info: ActiveSubjectInfo) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const DatabaseView: React.FC<DatabaseViewProps> = ({
  visible = true,
  databases,
  activeDbPath,
  h2nConfigPath,
  activeImportJob,
  startingImport,
  cancellingImport,
  onStartImport,
  onCancelImport,
  activeCompactJob,
  startingCompact,
  cancellingCompact,
  onStartCompact,
  onCancelCompact,
  onDismissCompactJob,
  onChangeH2nConfigPath,
  onActivateDatabase,
  onAutoImportEnabledChanged,
  onOpenSettings,
  onDatabasesChanged,
  onSubjectsChanged,
  subjectsRev = 0,
  catalog = [],
  aliases = [],
  aliasFolders = [],
  cohortFolders = [],
  onDetachSubject,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [tab, setTab] = useState<'dbs' | 'uploads' | 'quarantine' | 'aliases' | 'cohorts'>('dbs');

  // Create New DB (Name + Parent Folder with native Explorer picker; empty name prevents accidental creation!)
  const [newDbName, setNewDbName] = useState('');
  const [newDbParentDir, setNewDbParentDir] = useState(() => parentDirOf(activeDbPath));
  const [openingDb, setOpeningDb] = useState(false);
  const [activatingDbPath, setActivatingDbPath] = useState<string | null>(null);
  const [deleteTargetDb, setDeleteTargetDb] = useState<DatabaseInfo | null>(null);
  const [deletingDb, setDeletingDb] = useState(false);
  const [rebuildingSummary, setRebuildingSummary] = useState(false);
  const [backfillingFormats, setBackfillingFormats] = useState(false);

  useEffect(() => {
    if (!newDbParentDir && activeDbPath) {
      setNewDbParentDir(parentDirOf(activeDbPath));
    }
  }, [activeDbPath, newDbParentDir]);

  const resolvedNewDbPath = useMemo(
    () => joinDbPath(newDbParentDir, newDbName),
    [newDbParentDir, newDbName]
  );

  // Streaming Folder/File Importer (EV is ALWAYS ON; store_raw_text + optional Hero -> real nick!)
  const [importPath, setImportPath] = useState('');
  const [selectedImportPaths, setSelectedImportPaths] = useState<string[]>([]);
  const [storeRawText, setStoreRawText] = useState(true);
  const [renameHeroEnabled, setRenameHeroEnabled] = useState(false);
  const [renameHeroNick, setRenameHeroNick] = useState('');
  const [heroNickPresets, setHeroNickPresets] = useState<string[]>([]);
  const prevJobStatusRef = useRef<string | null>(activeImportJob?.status ?? null);

  useEffect(() => {
    let cancelled = false;
    api
      .getSettings()
      .then((s) => {
        if (cancelled) return;
        setRenameHeroEnabled(Boolean(s.import_rename_hero_enabled));
        setRenameHeroNick(s.import_rename_hero_nick ?? '');
        setHeroNickPresets(s.hero_nick_presets ?? []);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  const [compactTargetDb, setCompactTargetDb] = useState<DatabaseInfo | null>(null);
  const [confirmModal, setConfirmModal] = useState<{
    title: string;
    body: string;
    confirmLabel: string;
    onConfirm: () => Promise<void>;
  } | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);

  const [uploads, setUploads] = useState<UploadRecord[]>([]);
  const [uploadsDbUuid, setUploadsDbUuid] = useState<string>('');
  const [uploadsGen, setUploadsGen] = useState<number | null>(null);
  const [uploadSearch, setUploadSearch] = useState('');
  const [dbSearch, setDbSearch] = useState('');
  const [dbSort, setDbSort] = useState<'default' | 'name' | 'hands_desc' | 'size_desc'>('default');
  const [quarantine, setQuarantine] = useState<QuarantineItem[]>([]);
  const [quarantineTotal, setQuarantineTotal] = useState(0);
  const [quarantineOffset, setQuarantineOffset] = useState(0);
  const [quarantineLoading, setQuarantineLoading] = useState(false);
  const [quarantineSearch, setQuarantineSearch] = useState('');
  const [quarantineRoomFilter, setQuarantineRoomFilter] = useState('');
  const [expandedQId, setExpandedQId] = useState<number | null>(null);

  const [aliasEditorOpen, setAliasEditorOpen] = useState(false);
  const [editingAlias, setEditingAlias] = useState<AliasDto | null>(null);
  const [h2nAliasImportOpen, setH2nAliasImportOpen] = useState(false);

  const [cohorts, setCohorts] = useState<CohortDto[]>([]);
  const [cohortName, setCohortName] = useState('');
  const [cohortFolder, setCohortFolder] = useState('');
  const [creatingCohort, setCreatingCohort] = useState(false);
  const [cohortMinHandsText, setCohortMinHandsText] = useState('300');
  const [cohortConds, setCohortConds] = useState<Array<CohortCondition & { valueText: string }>>([
    { stat_id: 'VPIP', op: '>=', value: 20, valueText: '20' },
    { stat_id: 'VPIP', op: '<=', value: 30, valueText: '30' },
  ]);

  const loadSeqRef = useRef(0);
  const QUARANTINE_PAGE_SIZE = 100;

  const loadQuarantinePage = useCallback(
    async (nextOffset: number) => {
      if (!activeDbPath) return;
      const safeOffset = Math.max(0, nextOffset);
      const seq = loadSeqRef.current;
      setQuarantineLoading(true);
      try {
        const qRes = await api.listQuarantine({ limit: QUARANTINE_PAGE_SIZE, offset: safeOffset });
        if (seq !== loadSeqRef.current) return;
        if (qRes.items.length === 0 && safeOffset > 0 && qRes.total_live_quarantined > 0) {
          const fallbackRes = await api.listQuarantine({ limit: QUARANTINE_PAGE_SIZE, offset: 0 });
          if (seq !== loadSeqRef.current) return;
          setQuarantine(fallbackRes.items);
          setQuarantineTotal(fallbackRes.total_live_quarantined);
          setQuarantineOffset(0);
          setExpandedQId(null);
          return;
        }
        setQuarantine(qRes.items);
        setQuarantineTotal(qRes.total_live_quarantined);
        setQuarantineOffset(safeOffset);
        setExpandedQId(null);
      } catch {
        // Ignore if DB not initialized
      } finally {
        if (seq === loadSeqRef.current) setQuarantineLoading(false);
      }
    },
    [activeDbPath]
  );

  const loadOperationalData = useCallback(async () => {
    if (!activeDbPath) return;
    const seq = ++loadSeqRef.current;
    try {
      const [uRes, qRes, cRes] = await Promise.all([
        api.listUploads(),
        api.listQuarantine({ limit: QUARANTINE_PAGE_SIZE, offset: 0 }),
        api.listCohorts(),
      ]);
      if (seq !== loadSeqRef.current) return; // a newer load or a DB switch superseded this one
      setUploads(uRes.uploads);
      setUploadsDbUuid(uRes.db_uuid);
      setUploadsGen(uRes.manifest_generation);
      setQuarantine(qRes.items);
      setQuarantineTotal(qRes.total_live_quarantined);
      setQuarantineOffset(0);
      setCohorts(cRes.cohorts);
    } catch {
      // Ignore if DB not initialized
    }
  }, [activeDbPath]);

  useEffect(() => {
    setCompactTargetDb(null);
    setConfirmModal(null);
    setExpandedQId(null);
    setUploads([]);
    setUploadsDbUuid('');
    setUploadsGen(null);
    setQuarantineOffset(0);
    setQuarantineSearch('');
    setQuarantineRoomFilter('');
    setUploadSearch('');
    setImportPath('');
    setSelectedImportPaths([]);
  }, [activeDbPath]);

  useEffect(() => {
    if (!activeDbPath) {
      loadSeqRef.current++;
      setUploads([]);
      setUploadsDbUuid('');
      setUploadsGen(null);
      setQuarantine([]);
      setQuarantineTotal(0);
      setCohorts([]);
      return;
    }
    void loadOperationalData();
  }, [activeDbPath, subjectsRev, loadOperationalData]);

  // Reload uploads & quarantine automatically when a hoisted streaming import job completes
  useEffect(() => {
    const nextStatus = activeImportJob?.status ?? null;
    if (prevJobStatusRef.current === 'running' && nextStatus && nextStatus !== 'running') {
      void loadOperationalData();
    }
    prevJobStatusRef.current = nextStatus;
  }, [activeImportJob?.status, loadOperationalData]);

  const handlePickParentDirForNewDb = async () => {
    try {
      const res = await api.pickFolder({
        title: tr('Выбрать папку для новой базы (.pddb)', 'Select folder for new database (.pddb)'),
        initial_dir: newDbParentDir.trim() || parentDirOf(activeDbPath) || undefined,
      });
      if (!res.cancelled && res.path) {
        setNewDbParentDir(cleanPath(res.path));
      }
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось открыть диалог выбора папки', 'Failed to open folder picker')
      );
    }
  };

  const handleCreateDb = async () => {
    if (
      !resolvedNewDbPath ||
      openingDb ||
      deletingDb ||
      Boolean(activatingDbPath) ||
      activeImportJob?.status === 'running'
    ) {
      return;
    }
    setOpeningDb(true);
    try {
      const info = await api.openOrCreateDatabase(resolvedNewDbPath, true, true);
      setNewDbName('');
      onNotify('good', tr(`Создана и активирована база: ${info.name}`, `Created and activated DB: ${info.name}`));
      await onDatabasesChanged();
      await onSubjectsChanged();
      await loadOperationalData();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось создать базу', 'Failed to create database'));
    } finally {
      setOpeningDb(false);
    }
  };

  const handleOpenExistingDbViaPicker = async () => {
    if (openingDb || deletingDb || Boolean(activatingDbPath) || activeImportJob?.status === 'running') return;
    setOpeningDb(true);
    try {
      const res = await api.pickFolder({
        title: tr('Открыть существующую базу (.pddb)', 'Open existing database (.pddb)'),
        initial_dir: newDbParentDir.trim() || parentDirOf(activeDbPath) || undefined,
      });
      if (res.cancelled || !res.path) return;
      const picked = cleanPath(res.path);
      const info = await api.openOrCreateDatabase(picked, false, true);
      onNotify(
        'good',
        tr(`Открыта база: ${info.name} (${fmtInt(info.total_hands)} рук)`, `Opened DB: ${info.name} (${fmtInt(info.total_hands)} hands)`)
      );
      await onDatabasesChanged();
      await onSubjectsChanged();
      await loadOperationalData();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось открыть выбранную папку .pddb', 'Failed to open selected .pddb folder')
      );
    } finally {
      setOpeningDb(false);
    }
  };

  const handlePickImportFolder = async () => {
    try {
      const res = await api.pickFolder({
        title: tr('Выбрать папку с историей рук', 'Select hand history folder'),
        initial_dir: importPath.trim() || undefined,
      });
      if (!res.cancelled && res.path) {
        const picked = cleanPath(res.path);
        setImportPath(picked);
        setSelectedImportPaths([picked]);
      }
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось открыть диалог выбора папки', 'Failed to open folder picker')
      );
    }
  };

  const handlePickImportFiles = async () => {
    try {
      const res = await api.pickFiles({
        title: tr(
          'Выбрать файлы или архивы рук (.txt, .xml, .ots, .zip, .rar, .7z, .gz)',
          'Choose hand history files or archives (.txt, .xml, .ots, .zip, .rar, .7z, .gz)'
        ),
        multiple: true,
        filters: [
          {
            name: tr('Истории рук и архивы', 'Hand Histories & Archives'),
            extensions: ['txt', 'xml', 'ots', 'zip', 'rar', '7z', 'gz', 'hh', 'log'],
          },
        ],
      });
      if (!res.cancelled && res.paths.length > 0) {
        const cleaned = res.paths.map(cleanPath);
        setSelectedImportPaths(cleaned);
        setImportPath(cleaned.length === 1 ? cleaned[0] : '');
      }
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось открыть диалог выбора файлов', 'Failed to open file picker')
      );
    }
  };

  const handleActivateDb = async (path: string) => {
    if (activatingDbPath || openingDb || deletingDb || activeImportJob?.status === 'running') return;
    setActivatingDbPath(path);
    try {
      if (onActivateDatabase) {
        await onActivateDatabase(path);
        await loadOperationalData();
        return;
      }
      const info = await api.activateDatabase(path);
      const dbName = info?.name || fileBasename(path).replace(/\.pddb$/i, '');
      onNotify('good', tr(`Активна база «${dbName}»`, `Active database: "${dbName}"`));
      await onDatabasesChanged();
      await onSubjectsChanged();
      await loadOperationalData();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка переключения базы', 'Failed to switch database'));
    } finally {
      setActivatingDbPath(null);
    }
  };

  const handleConfirmDeleteDb = async () => {
    if (
      !deleteTargetDb ||
      deletingDb ||
      openingDb ||
      Boolean(activatingDbPath) ||
      activeImportJob?.status === 'running'
    ) {
      return;
    }
    setDeletingDb(true);
    try {
      const res = await api.deleteDatabase(deleteTargetDb.path);
      const freedText =
        res.freed_bytes > 0
          ? ` (${tr('освобождено', 'freed')} ${fmtBytes(res.freed_bytes, lang)})`
          : '';
      onNotify(
        'good',
        tr(
          `База «${deleteTargetDb.name}» удалена с диска${freedText}`,
          `Database "${deleteTargetDb.name}" deleted from disk${freedText}`
        )
      );
      setDeleteTargetDb(null);
      await onDatabasesChanged();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось удалить базу с диска', 'Failed to delete database from disk')
      );
    } finally {
      setDeletingDb(false);
    }
  };

  const effectiveImportPaths = useMemo(() => {
    if (selectedImportPaths.length > 1) return selectedImportPaths;
    if (importPath.trim()) return [importPath.trim()];
    return selectedImportPaths;
  }, [selectedImportPaths, importPath]);

  const handleStartStreamingImport = async () => {
    if (effectiveImportPaths.length === 0 || !activeDbPath) return;
    const targetHero = renameHeroEnabled ? renameHeroNick.trim() : '';
    if (renameHeroEnabled && !targetHero) {
      onNotify(
        'bad',
        tr(
          'Укажите ник для замены «Hero» или снимите галочку замены.',
          'Enter a nickname to replace "Hero", or uncheck the rename option.'
        )
      );
      return;
    }
    if (renameHeroEnabled && targetHero.toLowerCase() === 'hero') {
      onNotify(
        'bad',
        tr('Укажите свой реальный ник, отличный от «Hero».', 'Enter your real nickname (different from "Hero").')
      );
      return;
    }
    if (targetHero) {
      api
        .saveSettings({
          import_rename_hero_enabled: true,
          import_rename_hero_nick: targetHero,
        })
        .then((s) => setHeroNickPresets(s.hero_nick_presets ?? []))
        .catch(() => {});
    }
    await onStartImport(effectiveImportPaths, storeRawText, targetHero || null);
  };

  const handleToggleRenameHero = (checked: boolean) => {
    setRenameHeroEnabled(checked);
    api.saveSettings({ import_rename_hero_enabled: checked }).catch(() => {});
  };

  const handleRemoveHeroPreset = (nick: string) => {
    const next = heroNickPresets.filter((x) => x.toLowerCase() !== nick.toLowerCase());
    setHeroNickPresets(next);
    api.saveSettings({ hero_nick_presets: next }).catch(() => {});
  };

  const handleCancelImport = async () => {
    await onCancelImport();
  };

  const handleConfirmCompact = async () => {
    if (activeImportJob?.status === 'running' || activeCompactJob?.status === 'running') return;
    setCompactTargetDb(null);
    await onStartCompact();
  };

  const handleRebuildSummary = async () => {
    if (rebuildingSummary || activeImportJob?.status === 'running' || activeCompactJob?.status === 'running') return;
    setRebuildingSummary(true);
    try {
      await api.rebuildDatabaseSummary();
      onNotify('good', tr('Счётчики игроков обновлены', 'Player counters refreshed'));
      await onDatabasesChanged();
      await onSubjectsChanged();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Не удалось обновить счётчики', 'Failed to refresh counters'));
    } finally {
      setRebuildingSummary(false);
    }
  };

  const handleBackfillFormatsBuyins = async () => {
    if (backfillingFormats || activeImportJob?.status === 'running' || activeCompactJob?.status === 'running') return;
    setBackfillingFormats(true);
    try {
      const res = await api.backfillFormatsBuyins();
      onNotify(
        'good',
        tr(
          `Обновлены форматы/бай-ины: ${fmtInt(res.hands_updated)} рук (${fmtInt(res.segments_written)} сегм.), турнирные ID: ${fmtInt(res.tourney_hands_tagged)} рук`,
          `Updated formats & buy-ins: ${fmtInt(res.hands_updated)} hands (${fmtInt(res.segments_written)} segs), tournament IDs: ${fmtInt(res.tourney_hands_tagged)} hands`
        )
      );
      await onDatabasesChanged();
      await onSubjectsChanged();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось обновить форматы и бай-ины', 'Failed to refresh tournament formats & buy-ins')
      );
    } finally {
      setBackfillingFormats(false);
    }
  };

  const handleRollback = (upload: UploadRecord) => {
    if (activeImportJob?.status === 'running') return;
    if (!uploadsDbUuid) {
      onNotify(
        'bad',
        tr(
          'Список заливок не привязан к активной базе — обновите список',
          'Uploads list is not bound to the active database — please reload'
        )
      );
      return;
    }
    const targetDbUuid = uploadsDbUuid;
    const targetGen = uploadsGen;
    setConfirmModal({
      title: tr(`Откатить заливку #${upload.upload_id}?`, `Roll back upload #${upload.upload_id}?`),
      body: tr(
        `Заливка #${upload.upload_id} (${fileBasename(upload.source_path)}, ${fmtInt(upload.hands_inserted)} рук) будет помечена как откаченная, а её раздачи исключены из выборки.`,
        `Upload #${upload.upload_id} (${fileBasename(upload.source_path)}, ${fmtInt(upload.hands_inserted)} hands) will be rolled back and excluded from queries.`
      ),
      confirmLabel: tr('Откатить', 'Rollback'),
      onConfirm: async () => {
        try {
          const res = await api.rollbackUpload(upload.upload_id, {
            expected_db_uuid: targetDbUuid,
            expected_generation: targetGen,
          });
          if (!res.rolled_back) {
            onNotify(
              'info',
              tr(
                `Заливка #${upload.upload_id} уже была откачена или отсутствует`,
                `Upload #${upload.upload_id} was already rolled back or missing`
              )
            );
          } else {
            onNotify(
              'info',
              tr(`Заливка #${upload.upload_id} откачена мгновенно`, `Upload #${upload.upload_id} rolled back`)
            );
          }
          await onDatabasesChanged();
          await onSubjectsChanged();
          await loadOperationalData();
        } catch (err: unknown) {
          onNotify('bad', err instanceof Error ? err.message : tr('Ошибка отката заливки', 'Rollback failed'));
        }
      },
    });
  };

  const parsedMinHandsTrim = cohortMinHandsText.trim();
  const parsedMinHandsNum = Number(parsedMinHandsTrim);
  const cohortMinHandsValid =
    /^\d+$/.test(parsedMinHandsTrim) && Number.isFinite(parsedMinHandsNum) && parsedMinHandsNum >= 1;
  const cohortInvalidCondIndices = useMemo(() => {
    const invalid = new Set<number>();
    cohortConds.forEach((c, idx) => {
      const t = c.valueText.trim();
      const v = Number(t);
      if (!t || !Number.isFinite(v)) invalid.add(idx);
    });
    return invalid;
  }, [cohortConds]);
  const cohortFormValid =
    Boolean(cohortName.trim()) && cohortMinHandsValid && cohortInvalidCondIndices.size === 0;

  const handleCreateCohort = async () => {
    if (!cohortFormValid || creatingCohort) return;
    const parsedMinHands = Math.floor(parsedMinHandsNum);
    setCreatingCohort(true);
    try {
      const created = await api.createCohort({
        name: cohortName.trim(),
        mode: 'dynamic',
        folder: cohortFolder.trim(),
        rule: {
          min_hands: parsedMinHands,
          conditions: cohortConds.map(({ stat_id, op, valueText }) => ({
            stat_id,
            op,
            value: Number(valueText.trim()),
          })),
        },
      });
      setCohortName('');
      setCohortFolder('');
      onNotify(
        'good',
        tr(
          `Когорта «${created.name}» создана: ${fmtInt(created.member_count)} игроков`,
          `Cohort "${created.name}" created: ${fmtInt(created.member_count)} players`
        )
      );
      await loadOperationalData();
      await onSubjectsChanged();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка создания когорты', 'Failed to create cohort'));
    } finally {
      setCreatingCohort(false);
    }
  };

  const isImportRunning = activeImportJob?.status === 'running';
  // A batch may take minutes under the write lock. Distinguish a fresh
  // response with unchanged counters from an unanswered progress request.
  const [latePoll, setLatePoll] = useState(false);
  const [unchanged, setUnchanged] = useState(false);
  useEffect(() => {
    setLatePoll(false);
    if (!isImportRunning) return;
    const timer = window.setTimeout(() => setLatePoll(true), 5000);
    return () => window.clearTimeout(timer);
  }, [activeImportJob, isImportRunning]);
  useEffect(() => {
    setUnchanged(false);
    if (!isImportRunning) return;
    const timer = window.setTimeout(() => setUnchanged(true), 15000);
    return () => window.clearTimeout(timer);
  }, [
    isImportRunning,
    activeImportJob?.job_id,
    activeImportJob?.phase,
    activeImportJob?.bytes_read,
    activeImportJob?.files_done,
    activeImportJob?.hands_parsed,
    activeImportJob?.hands_inserted,
    activeImportJob?.hands_deduped,
    activeImportJob?.hands_quarantined,
  ]);
  const isCompactRunning = activeCompactJob?.status === 'running';
  const isJobRunning = isImportRunning || isCompactRunning;
  const visibleJob = useMemo(() => {
    if (!activeImportJob) return null;
    if (activeImportJob.status === 'running') return activeImportJob;
    if (!activeImportJob.db_path || !activeDbPath) return activeImportJob;
    return activeImportJob.db_path.toLowerCase() === activeDbPath.toLowerCase()
      ? activeImportJob
      : null;
  }, [activeImportJob, activeDbPath]);

  const visibleCompactJob = useMemo(() => {
    if (!activeCompactJob) return null;
    if (activeCompactJob.status === 'running') return activeCompactJob;
    if (!activeCompactJob.db_path || !activeDbPath) return activeCompactJob;
    return activeCompactJob.db_path.toLowerCase() === activeDbPath.toLowerCase()
      ? activeCompactJob
      : null;
  }, [activeCompactJob, activeDbPath]);

  const compactProgressPct = useMemo(() => {
    const j = visibleCompactJob;
    if (!j) return null;
    if (j.status === 'done') return 100;
    if (j.phase === 'cleanup') {
      const frac = j.cleanup_total > 0 ? j.cleanup_done / j.cleanup_total : 1;
      return Math.min(99, Math.round(96 + frac * 3));
    }
    if (j.phase === 'indexing') return 94;
    if (j.phase === 'backfilling_ev') return 2;
    if (j.hands_total > 0) {
      return Math.min(92, Math.round((j.hands_done / j.hands_total) * 92));
    }
    if (j.segments_total > 0) {
      return Math.min(92, Math.round((j.segments_done / j.segments_total) * 92));
    }
    return null;
  }, [visibleCompactJob]);

  const progressPct = (() => {
    if (!visibleJob) return null;
    if (visibleJob.status === 'done') return 100;
    if (visibleJob.phase === 'scanning') return null;
    if (visibleJob.bytes_total > 0) {
      return Math.max(0, Math.min(100, Math.round((visibleJob.bytes_read / visibleJob.bytes_total) * 100)));
    }
    if (visibleJob.files_total > 0) {
      return Math.max(0, Math.min(100, Math.round((visibleJob.files_done / visibleJob.files_total) * 100)));
    }
    return null;
  })();
  const displayedHandsPerSec = (() => {
    if (!visibleJob) return 0;
    if (visibleJob.status === 'running') {
      return visibleJob.instant_hands_per_sec ?? 0;
    }
    return visibleJob.hands_per_sec;
  })();

  return (
    <div className="view-pad">
      <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
        <div className="pd-seg db-subtabs-seg" role="tablist" aria-label={tr('Разделы баз данных', 'Database sections')}>
          <button type="button" role="tab" aria-selected={tab === 'dbs'} aria-pressed={tab === 'dbs'} onClick={() => setTab('dbs')}>
            {tr('Базы и Импорт', 'Databases & Import')}
          </button>
          <button type="button" role="tab" aria-selected={tab === 'uploads'} aria-pressed={tab === 'uploads'} onClick={() => setTab('uploads')}>
            {tr('Заливки', 'Uploads')} ({fmtInt(uploads.length)})
          </button>
          <button type="button" role="tab" aria-selected={tab === 'quarantine'} aria-pressed={tab === 'quarantine'} onClick={() => setTab('quarantine')}>
            {tr('Карантин', 'Quarantine')} ({fmtInt(quarantineTotal)})
          </button>
          <button type="button" role="tab" aria-selected={tab === 'aliases'} aria-pressed={tab === 'aliases'} onClick={() => setTab('aliases')}>
            {tr('Алиасы', 'Aliases')} ({fmtInt(aliases.length)})
          </button>
          <button type="button" role="tab" aria-selected={tab === 'cohorts'} aria-pressed={tab === 'cohorts'} onClick={() => setTab('cohorts')}>
            {tr('Когорты', 'Cohorts')} ({fmtInt(cohorts.length)})
          </button>
        </div>

        <button
          type="button"
          className="pd-btn sm ghost"
          style={{ marginLeft: 'auto' }}
          onClick={onOpenSettings}
          title={tr('Настройки, экспорт/импорт конфигов и сайзинги', 'Settings, config packs & sizing')}
        >
          <Settings size={14} />
          {tr('Настройки и конфиги', 'Settings & Packs')}
        </button>
      </div>

      {/* TAB 1: Databases, Streaming Importer & Native Explorer Pickers */}
      {tab === 'dbs' ? (
        <div className="db-dbs-scroll">
          <div className="db-action-grid" style={{ flex: 'none' }}>
            {/* Streaming Folder/File Importer */}
            <div className="pd-panel" style={{ padding: 13, display: 'grid', gridTemplateColumns: 'minmax(0, 1fr)', gap: 9, alignContent: 'start', minWidth: 0 }}>
              <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'space-between', gap: 8, minWidth: 0 }}>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 7, flex: 'none' }}>
                  <Upload size={15} style={{ color: 'var(--hero)' }} />
                  <b>{tr('Импорт рук в базу', 'Import Hands')}</b>
                </div>
                {activeDbPath ? (
                  <span
                    className="pd-badge gold"
                    title={cleanPath(activeDbPath)}
                    style={{ maxWidth: '100%', minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', display: 'inline-block' }}
                  >
                    {fileBasename(activeDbPath)}
                  </span>
                ) : null}
              </div>

              <div className="db-picker-row">
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={isJobRunning}
                  onClick={() => void handlePickImportFolder()}
                >
                  <FolderOpen size={13} />
                  {tr('Папка с руками…', 'Hands Folder…')}
                </button>
                <button
                  type="button"
                  className="pd-btn sm"
                  disabled={isJobRunning}
                  onClick={() => void handlePickImportFiles()}
                >
                  <FileArchive size={13} />
                  {tr('Файлы / архивы…', 'Files / Archives…')}
                </button>
              </div>

              <div className="form-inline">
                {selectedImportPaths.length > 1 ? (
                  <div className="db-multi-pill" title={selectedImportPaths.join('\n')}>
                    <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                      {tr('Выбрано файлов:', 'Selected files:')} <b>{selectedImportPaths.length}</b> ·{' '}
                      {selectedImportPaths.slice(0, 2).map(fileBasename).join(', ')}
                      {selectedImportPaths.length > 2 ? ` +${selectedImportPaths.length - 2}` : ''}
                    </span>
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      style={{ height: 22, padding: '0 4px' }}
                      disabled={isJobRunning}
                      aria-label={tr('Очистить выбор файлов', 'Clear selected files')}
                      onClick={() => {
                        setSelectedImportPaths([]);
                        setImportPath('');
                      }}
                    >
                      <X size={12} />
                    </button>
                  </div>
                ) : (
                  <input
                    className="pd-input mono"
                    style={{ flex: '1 1 220px', fontSize: 12.5 }}
                    value={importPath}
                    onChange={(e) => {
                      setImportPath(e.target.value);
                      setSelectedImportPaths(e.target.value.trim() ? [e.target.value.trim()] : []);
                    }}
                    placeholder={tr('Выберите папку или файлы кнопками выше...', 'Choose a folder or files using buttons above...')}
                    disabled={isJobRunning}
                  />
                )}
                <button
                  type="button"
                  className="pd-btn sm gold"
                  disabled={isJobRunning || startingImport || effectiveImportPaths.length === 0 || !activeDbPath}
                  onClick={() => void handleStartStreamingImport()}
                >
                  {startingImport ? tr('Запуск...', 'Starting...') : tr('Импортировать', 'Import')}
                </button>
              </div>

              <div style={{ display: 'grid', gap: 7 }}>
                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12.5, color: 'var(--dim)', cursor: 'pointer' }}>
                  <input
                    type="checkbox"
                    checked={storeRawText}
                    disabled={isJobRunning}
                    onChange={(e) => setStoreRawText(e.target.checked)}
                  />
                  {tr('Хранить копию исходного текста раздач (.txt)', 'Store raw hand history text copy (.txt)')}
                </label>

                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12.5, color: renameHeroEnabled ? 'var(--text)' : 'var(--dim)', cursor: 'pointer' }}>
                  <input
                    type="checkbox"
                    checked={renameHeroEnabled}
                    disabled={isJobRunning}
                    onChange={(e) => handleToggleRenameHero(e.target.checked)}
                  />
                  {tr(
                    'Заменять «Hero» на свой ник',
                    'Replace "Hero" with my nick'
                  )}
                </label>

                {renameHeroEnabled ? (
                  <div
                    style={{
                      display: 'grid',
                      gap: 6,
                      padding: '8px 10px',
                      borderRadius: 9,
                      border: '1px solid var(--accent-border)',
                      background: 'var(--accent-soft)',
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                      <input
                        className="pd-input"
                        style={{ flex: '1 1 180px', height: 29, fontSize: 12.5 }}
                        value={renameHeroNick}
                        disabled={isJobRunning}
                        onChange={(e) => setRenameHeroNick(e.target.value)}
                        onBlur={() => {
                          const trimmed = renameHeroNick.trim();
                          if (trimmed && trimmed.toLowerCase() !== 'hero') {
                            api
                              .saveSettings({ import_rename_hero_nick: trimmed })
                              .then((s) => setHeroNickPresets(s.hero_nick_presets ?? []))
                              .catch(() => {});
                          }
                        }}
                        placeholder={tr('Ник игрока (например, Hero123)', 'Player nick (e.g. Hero123)')}
                        aria-label={tr('Ник для замены Hero', 'Nickname to replace Hero')}
                      />
                      {heroNickPresets.length > 0 ? (
                        <div style={{ display: 'flex', alignItems: 'center', gap: 4, flexWrap: 'wrap' }}>
                          {heroNickPresets.slice(0, 6).map((preset) => {
                            const active = renameHeroNick.trim().toLowerCase() === preset.toLowerCase();
                            return (
                              <span
                                key={preset}
                                style={{
                                  display: 'inline-flex',
                                  alignItems: 'center',
                                  gap: 3,
                                  padding: '2px 7px',
                                  borderRadius: 999,
                                  fontSize: 11.5,
                                  border: active ? '1px solid var(--accent-border)' : '1px solid var(--line)',
                                  background: active ? 'var(--accent-bg)' : 'var(--surface-sub)',
                                  color: active ? 'var(--accent)' : 'var(--text)',
                                }}
                              >
                                <button
                                  type="button"
                                  disabled={isJobRunning}
                                  style={{
                                    background: 'none',
                                    border: 'none',
                                    color: 'inherit',
                                    padding: 0,
                                    cursor: 'pointer',
                                    font: 'inherit',
                                  }}
                                  onClick={() => {
                                    setRenameHeroNick(preset);
                                    api.saveSettings({ import_rename_hero_nick: preset }).catch(() => {});
                                  }}
                                >
                                  {preset}
                                </button>
                                <button
                                  type="button"
                                  disabled={isJobRunning}
                                  aria-label={tr(`Удалить ник ${preset}`, `Remove preset ${preset}`)}
                                  style={{
                                    background: 'none',
                                    border: 'none',
                                    color: 'var(--faint)',
                                    padding: 0,
                                    cursor: 'pointer',
                                    display: 'inline-flex',
                                    alignItems: 'center',
                                  }}
                                  onClick={() => handleRemoveHeroPreset(preset)}
                                >
                                  <X size={10} />
                                </button>
                              </span>
                            );
                          })}
                        </div>
                      ) : null}
                    </div>
                    <span className="faint" style={{ fontSize: 11.5, lineHeight: 1.35 }}>
                      {tr(
                        'Меняет только анонимный «Hero», обычные ники не затрагивает.',
                        'Replaces only anonymous "Hero", leaving regular nicknames intact.'
                      )}
                    </span>
                  </div>
                ) : null}
              </div>
            </div>

            {/* Create New DB / Open Existing DB via Native Explorer */}
            <div
              className="pd-panel"
              style={{
                padding: 13,
                display: 'grid',
                gridTemplateColumns: 'minmax(0, 1fr)',
                gap: 9,
                alignContent: 'start',
                minWidth: 0,
                order: activeDbPath ? 0 : -1,
                borderColor: !activeDbPath ? 'var(--accent-border)' : undefined,
              }}
            >
              <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'space-between', gap: 8, minWidth: 0 }}>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                  <FolderPlus size={15} style={{ color: 'var(--accent)' }} />
                  <b>{tr('Создать или открыть базу', 'Create or Open Database')}</b>
                </div>
                <button
                  type="button"
                  className="pd-btn xs"
                  disabled={openingDb || deletingDb || Boolean(activatingDbPath) || isJobRunning}
                  onClick={() => void handleOpenExistingDbViaPicker()}
                  title={tr('Выбрать существующую папку .pddb в Проводнике Windows', 'Pick existing .pddb folder in File Explorer')}
                >
                  <FolderOpen size={12} />
                  {tr('Открыть .pddb…', 'Open .pddb…')}
                </button>
              </div>

              <div className="db-create-grid">
                <div className="form-row">
                  <label htmlFor="new-db-name">{tr('Название базы', 'Database name')}</label>
                  <input
                    id="new-db-name"
                    className="pd-input"
                    style={{ width: '100%', minWidth: 0, fontSize: 12.5 }}
                    value={newDbName}
                    disabled={isJobRunning}
                    onChange={(e) => setNewDbName(e.target.value)}
                    placeholder={tr('my_database', 'my_database')}
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="new-db-parent">{tr('Папка хранения', 'Parent folder')}</label>
                  <div style={{ display: 'flex', gap: 6, minWidth: 0 }}>
                    <input
                      id="new-db-parent"
                      className="pd-input mono"
                      style={{ flex: '1 1 0', minWidth: 0, fontSize: 12 }}
                      value={newDbParentDir}
                      disabled={isJobRunning}
                      title={newDbParentDir || undefined}
                      onChange={(e) => setNewDbParentDir(e.target.value)}
                      placeholder="D:\Bulochka-h5"
                    />
                    <button
                      type="button"
                      className="pd-btn sm"
                      style={{ flex: 'none' }}
                      disabled={isJobRunning}
                      onClick={() => void handlePickParentDirForNewDb()}
                      title={tr('Выбрать папку в Проводнике Windows', 'Pick folder in File Explorer')}
                    >
                      <FolderOpen size={13} />
                      {tr('Папка…', 'Browse…')}
                    </button>
                  </div>
                </div>
              </div>

              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, minWidth: 0 }}>
                <span
                  className="faint mono"
                  style={{ flex: '1 1 0', fontSize: 11.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', minWidth: 0 }}
                  title={resolvedNewDbPath || undefined}
                >
                  {resolvedNewDbPath
                    ? resolvedNewDbPath
                    : tr('Укажите имя и папку для новой базы.', 'Choose a name and folder for the new database.')}
                </span>
                <button
                  type="button"
                  className="pd-btn sm gold"
                  style={{ flex: 'none' }}
                  disabled={openingDb || deletingDb || Boolean(activatingDbPath) || isJobRunning || !resolvedNewDbPath}
                  onClick={() => void handleCreateDb()}
                >
                  <Plus size={13} />
                  {openingDb ? tr('Создание...', 'Creating...') : tr('Создать базу', 'Create DB')}
                </button>
              </div>
            </div>
          </div>

          {/* Background Auto-Import Watch Folders (Rooms, H2N3, Custom GG / CoinPoker Drop Folders) */}
          <AutoImportCard
            visible={visible && tab === 'dbs'}
            activeDbPath={activeDbPath}
            databases={databases}
            heroNickPresets={heroNickPresets}
            defaultHeroNick={renameHeroNick}
            onAutoImported={async () => {
              await onDatabasesChanged();
              await onSubjectsChanged();
            }}
            onAutoImportEnabledChanged={onAutoImportEnabledChanged}
            onNotify={onNotify}
          />

          {/* Live Streaming Import Progress / Result Card */}
          {visibleJob ? (
            <div
              className="pd-panel"
              style={{
                flex: 'none',
                padding: 13,
                borderColor:
                  visibleJob.status === 'done'
                    ? 'var(--hero-border)'
                    : visibleJob.status === 'error'
                      ? 'rgba(242, 119, 122, 0.45)'
                      : 'var(--accent-border)',
                display: 'grid',
                gap: 9,
              }}
            >
              <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
                <span
                  className={`pd-badge ${
                    visibleJob.status === 'done'
                      ? 'green'
                      : visibleJob.status === 'error'
                        ? 'red'
                        : visibleJob.status === 'cancelled'
                          ? ''
                          : 'gold'
                  }`}
                >
                  {visibleJob.status === 'running'
                    ? visibleJob.phase === 'scanning'
                      ? tr('Сканирование…', 'Scanning…')
                      : visibleJob.phase === 'extracting'
                        ? tr('Распаковка архива…', 'Extracting archive…')
                        : visibleJob.phase === 'finishing'
                          ? tr('Завершение…', 'Finalizing…')
                          : tr('Импорт идёт', 'Importing')
                    : visibleJob.status === 'done'
                      ? `${tr('Завершено', 'Done')}${visibleJob.upload_id ? ` · ${tr('заливка', 'upload')} #${visibleJob.upload_id}` : ''}`
                      : visibleJob.status === 'cancelled'
                        ? tr('Остановлено', 'Stopped')
                        : tr('Ошибка', 'Error')}
                </span>
                {visibleJob.db_path &&
                visibleJob.db_path.toLowerCase() !== activeDbPath?.toLowerCase() ? (
                  <span className="pd-badge" title={cleanPath(visibleJob.db_path)}>
                    {fileBasename(visibleJob.db_path)}
                  </span>
                ) : null}
                {visibleJob.current_file ? (
                  <span
                    className="dim mono"
                    style={{ fontSize: 12, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', maxWidth: 420 }}
                    title={cleanPath(visibleJob.current_file)}
                  >
                    {fileBasename(visibleJob.current_file)}
                  </span>
                ) : null}
                <span style={{ marginLeft: 'auto', fontWeight: 700, color: 'var(--accent)', fontSize: 13 }}>
                  {progressPct != null && !(isImportRunning && visibleJob.phase === 'scanning') ? `${progressPct}% · ` : ''}
                  {isImportRunning && latePoll
                    ? tr('Ждём ответа сервера…', 'Waiting for server…')
                    : isImportRunning && unchanged
                      ? tr('Счётчики без изменений', 'Counters unchanged')
                      : isImportRunning && visibleJob.phase === 'scanning'
                        ? tr('Сканирование файлов…', 'Scanning files…')
                        : isImportRunning && visibleJob.phase === 'extracting' && displayedHandsPerSec <= 0
                          ? tr('Распаковка…', 'Extracting…')
                          : `${Math.round(displayedHandsPerSec).toLocaleString(lang === 'en' ? 'en-US' : 'ru-RU')} ${tr('рук/с', 'hands/s')}`}
                </span>
                {isImportRunning ? (
                  <button
                    type="button"
                    className="pd-btn xs danger"
                    disabled={cancellingImport}
                    onClick={() => void handleCancelImport()}
                    title={tr('Остановить текущий импорт (уже залитые чанки сохранятся)', 'Stop current import (already flushed chunks stay saved)')}
                  >
                    <Square size={11} />
                    {cancellingImport ? tr('Остановка…', 'Stopping…') : tr('Остановить', 'Stop')}
                  </button>
                ) : null}
              </div>

              <div className="imp-progress-bar" role="progressbar" aria-valuenow={progressPct ?? undefined} aria-valuemin={0} aria-valuemax={100}>
                <div
                  className={`imp-progress-fill ${progressPct == null && isImportRunning ? 'indeterminate' : ''}`}
                  style={progressPct != null ? { width: `${progressPct}%` } : undefined}
                />
              </div>

              <div className="imp-metrics-row">
                <span>
                  {tr('Файлов:', 'Files:')} <b>{fmtInt(visibleJob.files_done)} / {fmtInt(visibleJob.files_total)}</b>
                </span>
                {isImportRunning && visibleJob.hands_inserted === 0 && visibleJob.hands_deduped === 0 && visibleJob.hands_parsed > 0 ? (
                  <span>
                    {tr('Обработано:', 'Parsed:')} <b>{fmtInt(visibleJob.hands_parsed)}</b>
                  </span>
                ) : null}
                <span>
                  {tr('Добавлено:', 'Inserted:')} <b className="pos-val">{fmtInt(visibleJob.hands_inserted)}</b>
                </span>
                <span>
                  {tr('Дубли:', 'Dupes:')} <b>{fmtInt(visibleJob.hands_deduped)}</b>
                </span>
                <span>
                  {tr('Карантин:', 'Quarantine:')}{' '}
                  <b className={visibleJob.hands_quarantined > 0 ? 'neg-val' : undefined}>
                    {fmtInt(visibleJob.hands_quarantined)}
                  </b>
                </span>
                <span>
                  {tr('Размер базы:', 'DB size:')} <b>{fmtBytes(visibleJob.db_size_bytes, lang)}</b>
                </span>
                {isImportRunning && !latePoll && !unchanged ? (
                  <span>
                    {tr('Осталось:', 'ETA:')} <b>{fmtDurationSec(visibleJob.eta_sec)}</b>
                  </span>
                ) : null}
                {isImportRunning ? (
                  <span>
                    {tr('Прошло:', 'Elapsed:')}{' '}
                    <b>{formatImportClock(visibleJob.elapsed_sec)}</b>
                  </span>
                ) : (
                  <span>
                    {tr('Время:', 'Elapsed:')} <b>{fmtDurationSec(visibleJob.elapsed_sec)}</b>
                  </span>
                )}
              </div>

              {visibleJob.warnings && visibleJob.warnings.length > 0 ? (
                <div
                  style={{
                    color: 'var(--accent)',
                    background: 'var(--accent-bg)',
                    border: '1px solid var(--accent-border)',
                    borderRadius: 7,
                    padding: '6px 9px',
                    fontSize: 12,
                    display: 'grid',
                    gap: 3,
                    maxHeight: 180,
                    overflowY: 'auto',
                  }}
                >
                  {visibleJob.warnings.slice(0, 5).map((w, idx) => (
                    <div key={idx}>{w}</div>
                  ))}
                  {visibleJob.warnings.length > 5 ? (
                    <div className="dim">+{visibleJob.warnings.length - 5}…</div>
                  ) : null}
                </div>
              ) : null}

              {visibleJob.error ? (
                <div style={{ color: 'var(--a-allin)', fontSize: 12.5 }}>{visibleJob.error}</div>
              ) : null}
            </div>
          ) : null}

          {/* Live Non-Blocking Compaction Progress Card (phase, segments, hands/s, ETA, disk delta, safe Stop) */}
          {visibleCompactJob ? (() => {
            const cj = visibleCompactJob;
            const cRunning = cj.status === 'running';
            const canCancelCompact = cRunning && cj.phase !== 'indexing' && cj.phase !== 'cleanup';
            const diskSaved = cj.disk_bytes_before - cj.disk_bytes_after;
            const phaseLabel =
              cj.status === 'done'
                ? tr('Компакция завершена', 'Compaction completed')
                : cj.status === 'cancelled'
                  ? tr('Компакция остановлена', 'Compaction stopped')
                  : cj.status === 'error'
                    ? tr('Ошибка компакции', 'Compaction error')
                    : cj.phase === 'backfilling_ev'
                      ? tr('Досчёт EV-оверлеев…', 'Backfilling EV overlays…')
                      : cj.phase === 'flushing'
                      ? tr('Сжатие нового сегмента…', 'Compressing new segment…')
                      : cj.phase === 'indexing'
                        ? tr('Пересборка индексов…', 'Rebuilding indices…')
                        : cj.phase === 'cleanup'
                          ? tr('Очистка старых сегментов…', 'Cleaning up old segments…')
                          : tr('Переупаковка сегментов', 'Repacking segments');
            return (
              <div
                className="pd-panel"
                data-compact-job-card="1"
                style={{
                  flex: 'none',
                  padding: 13,
                  borderColor:
                    cj.status === 'done'
                      ? 'var(--hero-border)'
                      : cj.status === 'error'
                        ? 'rgba(242, 119, 122, 0.45)'
                        : cRunning
                          ? 'var(--accent-border)'
                          : 'var(--line-2)',
                  display: 'grid',
                  gap: 9,
                }}
              >
                <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
                  <span
                    className={`pd-badge ${
                      cj.status === 'done'
                        ? 'green'
                        : cj.status === 'error'
                          ? 'red'
                          : cj.status === 'cancelled'
                            ? ''
                            : 'gold'
                    }`}
                  >
                    <Layers size={11} style={{ marginRight: 4, verticalAlign: -1 }} />
                    {phaseLabel}
                  </span>
                  <span className="dim mono" style={{ fontSize: 12 }}>
                    {cj.db_name}
                  </span>
                  <span className="num" style={{ marginLeft: 'auto', fontWeight: 700, color: 'var(--accent)', fontSize: 13 }}>
                    {compactProgressPct != null ? `${compactProgressPct}%` : ''}
                    {cj.hands_per_sec > 10
                      ? `${compactProgressPct != null ? ' · ' : ''}${Math.round(cj.hands_per_sec).toLocaleString(lang === 'en' ? 'en-US' : 'ru-RU')} ${tr('рук/с', 'hands/s')}`
                      : ''}
                  </span>
                  {cRunning ? (
                    <button
                      type="button"
                      className="pd-btn xs danger"
                      disabled={!canCancelCompact || cancellingCompact}
                      onClick={() => void onCancelCompact()}
                      title={
                        canCancelCompact
                          ? tr(
                              'Безопасно остановить компакцию и удалить временные файлы (исходная база останется нетронутой)',
                              'Safely stop compaction and remove temp files (original DB stays untouched)'
                            )
                          : tr('Финальное переключение базы (~1 сек)…', 'Finalizing atomic switch (~1s)…')
                      }
                    >
                      <Square size={11} />
                      {!canCancelCompact
                        ? tr('Завершение…', 'Finalizing…')
                        : cancellingCompact
                          ? tr('Остановка…', 'Stopping…')
                          : tr('Остановить', 'Stop')}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="pd-btn xs ghost icon-only"
                      onClick={onDismissCompactJob}
                      aria-label={tr('Скрыть отчёт компакции', 'Dismiss compaction report')}
                    >
                      <X size={13} />
                    </button>
                  )}
                </div>

                <div
                  className="imp-progress-bar"
                  role="progressbar"
                  aria-valuenow={compactProgressPct ?? undefined}
                  aria-valuemin={0}
                  aria-valuemax={100}
                >
                  <div
                    className={`imp-progress-fill ${compactProgressPct == null && cRunning ? 'indeterminate' : ''}`}
                    style={compactProgressPct != null ? { width: `${compactProgressPct}%` } : undefined}
                  />
                </div>

                <div className="imp-metrics-row">
                  <span>
                    {tr('Сегменты:', 'Segments:')}{' '}
                    <b>
                      {cj.status === 'done'
                        ? `${fmtInt(cj.segments_total)} → ${fmtInt(cj.segments_after)}`
                        : `${fmtInt(cj.segments_done)} / ${fmtInt(cj.segments_total)}`}
                    </b>
                  </span>
                  <span>
                    {tr('Рук:', 'Hands:')}{' '}
                    <b>
                      {cj.status === 'done'
                        ? fmtInt(cj.hands_kept)
                        : `${fmtInt(cj.hands_done)} / ${fmtInt(cj.hands_total)}`}
                    </b>
                  </span>
                  {cj.hands_purged > 0 ? (
                    <span>
                      {tr('Очищено откаченных:', 'Purged rolled-back:')}{' '}
                      <b className="pos-val">{fmtInt(cj.hands_purged)}</b>
                    </span>
                  ) : null}
                  {cj.phase === 'cleanup' && cj.cleanup_total > 0 ? (
                    <span>
                      {tr('Удаление старых:', 'Removing old:')}{' '}
                      <b>
                        {fmtInt(cj.cleanup_done)} / {fmtInt(cj.cleanup_total)}
                      </b>
                    </span>
                  ) : null}
                  <span>
                    {tr('На диске:', 'On disk:')}{' '}
                    <b>
                      {cj.status === 'done'
                        ? `${fmtBytes(cj.disk_bytes_before, lang)} → ${fmtBytes(cj.disk_bytes_after, lang)}`
                        : fmtBytes(cj.disk_bytes_before, lang)}
                    </b>
                    {cj.status === 'done' && diskSaved > 1024 * 1024 ? (
                      <span className="pos-val" style={{ marginLeft: 5 }}>
                        (−{fmtBytes(diskSaved, lang)})
                      </span>
                    ) : null}
                  </span>
                  {cRunning ? (
                    <span>
                      {tr('Осталось:', 'ETA:')} <b>{fmtDurationSec(cj.eta_sec)}</b>
                    </span>
                  ) : (
                    <span>
                      {tr('Время:', 'Elapsed:')} <b>{fmtDurationSec(cj.elapsed_sec)}</b>
                    </span>
                  )}
                </div>

                {cRunning ? (
                  <div className="faint" style={{ fontSize: 11.5 }}>
                    {tr(
                      'Попапы, ресерчи и реплеер продолжают работать во время компакции.',
                      'Popups, research, and hand viewer remain responsive during compaction.'
                    )}
                  </div>
                ) : cj.status === 'cancelled' ? (
                  <div className="dim" style={{ fontSize: 12 }}>
                    {tr(
                      'Временные файлы удалены, исходная база данных осталась без изменений.',
                      'Temporary files were cleaned up; the original database is untouched.'
                    )}
                  </div>
                ) : cj.error ? (
                  <div style={{ color: 'var(--a-allin)', fontSize: 12.5 }}>{cj.error}</div>
                ) : null}
              </div>
            );
          })() : null}

          {/* Active & Registered .pddb Cards (clean ellipsis path, nowrap Б/руку, hide unneeded Компакция & Карантин: 0!) */}
          {databases.length > 4 || dbSearch.trim() ? (
            <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8, flex: 'none' }}>
              <div style={{ position: 'relative', flex: '1 1 220px', maxWidth: 340, display: 'flex', alignItems: 'center' }}>
                <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)', pointerEvents: 'none' }} />
                <input
                  className="pd-input sm"
                  data-testid="db-list-search"
                  style={{ width: '100%', paddingLeft: 28 }}
                  value={dbSearch}
                  onChange={(e) => setDbSearch(e.target.value)}
                  placeholder={tr('Поиск баз данных…', 'Search databases…')}
                />
              </div>
              <PdSelect
                size="sm"
                ariaLabel={tr('Сортировка баз данных', 'Sort databases')}
                style={{ width: 195 }}
                value={dbSort}
                onChange={(v) => setDbSort(v as 'default' | 'name' | 'hands_desc' | 'size_desc')}
                options={[
                  { value: 'default', label: tr('По умолчанию (активная)', 'Default (active)') },
                  { value: 'name', label: tr('По названию (A–Z)', 'By name (A–Z)') },
                  { value: 'hands_desc', label: tr('Больше рук сначала', 'Most hands first') },
                  { value: 'size_desc', label: tr('Больше на диске', 'Largest size first') },
                ]}
              />
            </div>
          ) : null}
          <div className="db-grid" style={{ flex: 'none' }}>
            {(() => {
              const dq = dbSearch.trim().toLowerCase();
              const filteredDbs = databases.filter(
                (db) => !dq || db.name.toLowerCase().includes(dq) || cleanPath(db.path).toLowerCase().includes(dq)
              );
              const visibleDbs =
                dbSort === 'default'
                  ? filteredDbs
                  : [...filteredDbs].sort((a, b) => {
                      if (dbSort === 'name') return a.name.localeCompare(b.name);
                      if (dbSort === 'hands_desc') return b.total_hands - a.total_hands || a.name.localeCompare(b.name);
                      return b.disk_bytes - a.disk_bytes || a.name.localeCompare(b.name);
                    });
              if (databases.length > 0 && visibleDbs.length === 0) {
                return (
                  <div className="pd-empty" style={{ gridColumn: '1 / -1' }}>
                    {tr('Базы данных по фильтру не найдены.', 'No databases match filter.')}
                  </div>
                );
              }
              return visibleDbs.map((db) => {
              const displayPath = cleanPath(db.path);
              const isSummaryLoading = Boolean(db.summary_loading);
              const bytesPerHand = isSummaryLoading
                ? null
                : db.bytes_per_hand != null
                  ? db.bytes_per_hand
                  : db.total_hands > 0
                    ? db.disk_bytes / db.total_hands
                    : null;
              const optimalSegments = Math.max(1, Math.ceil(db.total_hands / 500_000));
              const needsCompaction =
                !isSummaryLoading &&
                (db.tombstoned_hands > 0 ||
                  (db.active_segments >= 12 &&
                    (db.active_segments >= optimalSegments * 2 ||
                      db.active_segments >= optimalSegments + 20)));
              const needsFormatsBackfill =
                !isSummaryLoading && Boolean(db.needs_formats_backfill) && db.total_hands > 0;
              const compactBtnLabel =
                db.tombstoned_hands > 0
                  ? tr(`Компакция (−${fmtInt(db.tombstoned_hands)} отк.)`, `Compact (−${fmtInt(db.tombstoned_hands)} purged)`)
                  : tr(
                      `Компакция (${fmtInt(db.active_segments)} → ~${fmtInt(optimalSegments)} сегм.)`,
                      `Compact (${fmtInt(db.active_segments)} → ~${fmtInt(optimalSegments)} segs)`
                    );
              return (
                <div key={db.path} className={`db-card ${db.is_active ? 'active' : ''}`}>
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                    <div style={{ display: 'inline-flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
                      <Database size={15} style={{ color: db.is_active ? 'var(--accent)' : 'var(--dim)', flex: 'none' }} />
                      <b style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                        {db.name}
                      </b>
                    </div>
                    {db.is_active ? <span className="pd-badge gold">{tr('Активна', 'Active')}</span> : null}
                  </div>
                  <div
                    className="faint mono"
                    style={{ fontSize: 11.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}
                    title={displayPath}
                  >
                    {displayPath}
                  </div>
                  <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: '5px 12px', fontSize: 12.5 }}>
                    <span style={{ whiteSpace: 'nowrap' }}>{tr('Рук:', 'Hands:')} <b>{isSummaryLoading ? '…' : fmtInt(db.total_hands)}</b></span>
                    <span style={{ whiteSpace: 'nowrap' }}>{tr('Игроков:', 'Players:')} <b>{isSummaryLoading ? '…' : fmtInt(db.unique_players)}</b></span>
                    <span style={{ whiteSpace: 'nowrap' }}>{tr('На диске:', 'On disk:')} <b>{isSummaryLoading ? '…' : fmtBytes(db.disk_bytes, lang)}</b></span>
                    <span style={{ whiteSpace: 'nowrap' }}>
                      {tr('Плотность:', 'Density:')}{' '}
                      <b>{isSummaryLoading ? '…' : bytesPerHand != null ? `${fmtInt(bytesPerHand)} ${tr('Б/руку', 'B/hand')}` : '--'}</b>
                    </span>
                    {db.active_segments > 1 ? (
                      <span style={{ whiteSpace: 'nowrap' }}>{tr('Сегментов:', 'Segments:')} <b>{fmtInt(db.active_segments)}</b></span>
                    ) : null}
                    {db.quarantined_hands > 0 ? (
                      <span style={{ whiteSpace: 'nowrap' }}>
                        {tr('Карантин:', 'Quarantine:')} <b className="neg-val">{fmtInt(db.quarantined_hands)}</b>
                      </span>
                    ) : null}
                  </div>
                  {db.game_types && db.game_types.length > 0 ? (
                    <div className="db-game-pills">
                      {db.game_types.map((gt) => (
                        <span key={gt.game_type} className="db-game-pill">
                          <b>{shortGameTag(gt.game_type)}</b>
                          <span>{fmtInt(gt.count)}</span>
                        </span>
                      ))}
                    </div>
                  ) : null}
                  {db.is_active && (db.summary_dirty || db.ev_overlay_backfill_pending) ? (
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: 8,
                        padding: '6px 9px',
                        borderRadius: 6,
                        background: 'rgba(255,255,255,0.03)',
                        border: '1px solid var(--border)',
                        fontSize: 12,
                        color: 'var(--dim)',
                      }}
                    >
                      <span>
                        {db.ev_overlay_backfill_pending && db.summary_dirty
                          ? tr(
                              'Нужен пересчёт All-in EV для ранее догруженных карт и обновление сводки игроков (EV в статах, графиках и счётчиках устарел).',
                              'All-in EV backfill for legacy merged hole cards and player counter refresh are pending (EV in stats, graphs, and counters is stale).'
                            )
                          : db.ev_overlay_backfill_pending
                            ? tr(
                                'Для ранее догруженных шоудаун-карт не завершён пересчёт All-in EV (EV в статах, графиках и сводке устарел до пересчёта).',
                                'All-in EV backfill is pending for legacy merged hole cards (EV in stats, graphs, and summary is stale until refreshed).'
                              )
                            : tr(
                                'Сводка игроков устарела после прерванного импорта (попапы точны).',
                                'Player counters need a refresh after an interrupted import (popups stay exact).'
                              )}
                      </span>
                      <button
                        type="button"
                        className="pd-btn sm"
                        disabled={rebuildingSummary || isJobRunning}
                        onClick={() => void handleRebuildSummary()}
                        style={{ flex: 'none' }}
                      >
                        {db.ev_overlay_backfill_pending
                          ? rebuildingSummary
                            ? tr('Пересчитываю EV…', 'Recalculating EV…')
                            : tr('Пересчитать EV', 'Recalculate EV')
                          : rebuildingSummary
                            ? tr('Обновляю…', 'Refreshing…')
                            : tr('Обновить счётчики', 'Refresh counters')}
                      </button>
                    </div>
                  ) : null}
                  {!db.is_active && db.ev_overlay_backfill_pending ? (
                    <div style={{ fontSize: 11, color: '#f59e0b' }}>
                      {tr(
                        'Ожидает пересчёт All-in EV для ранее догруженных карт (откройте базу и нажмите «Пересчитать EV»).',
                        'All-in EV backfill pending for legacy merged hole cards (activate DB and click "Recalculate EV").'
                      )}
                    </div>
                  ) : null}
                  {!db.is_active || needsCompaction || (db.is_active && needsFormatsBackfill) ? (
                    <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginTop: 2, justifyContent: 'space-between', alignItems: 'center' }}>
                      {!db.is_active ? (
                        <>
                          <button
                            type="button"
                            className="pd-btn sm gold"
                            disabled={openingDb || deletingDb || Boolean(activatingDbPath) || isJobRunning}
                            onClick={() => void handleActivateDb(db.path)}
                          >
                            {activatingDbPath === db.path
                              ? tr('Открываю...', 'Opening...')
                              : tr('Активировать', 'Activate')}
                          </button>
                          <button
                            type="button"
                            className="pd-btn sm ghost-danger"
                            disabled={openingDb || deletingDb || Boolean(activatingDbPath) || isJobRunning}
                            title={tr('Удалить базу данных с диска навсегда', 'Permanently delete database from disk')}
                            onClick={() => setDeleteTargetDb(db)}
                          >
                            <Trash2 size={13} />
                            {tr('Удалить', 'Delete')}
                          </button>
                        </>
                      ) : (
                        <>
                          {needsCompaction ? (
                            <button
                              type="button"
                              className="pd-btn sm"
                              disabled={startingCompact || isJobRunning}
                              onClick={() => setCompactTargetDb(db)}
                              title={tr(
                                'Склеить мелкие сегменты в крупные и физически очистить откаченные руки (с прогрессом и отменой)',
                                'Merge small segments into large chunks and reclaim rolled-back space (with live progress & cancel)'
                              )}
                            >
                              <Layers size={13} />
                              {isCompactRunning
                                ? tr(
                                    `Компакция ${compactProgressPct != null ? `${compactProgressPct}%` : '…'}`,
                                    `Compacting ${compactProgressPct != null ? `${compactProgressPct}%` : '…'}`
                                  )
                                : startingCompact
                                  ? tr('Запуск…', 'Starting…')
                                  : compactBtnLabel}
                            </button>
                          ) : null}
                          {needsFormatsBackfill ? (
                            <button
                              type="button"
                              className="pd-btn sm"
                              data-testid="btn-backfill-formats-buyins"
                              disabled={backfillingFormats || isJobRunning}
                              onClick={() => void handleBackfillFormatsBuyins()}
                              title={tr(
                                'Переклассифицировать форматы GG/PKO/Mystery/Сателлитов и бай-ины по сохранённым раздачам без переимпорта',
                                'Reclassify tournament formats and USD buy-ins/currencies in place from stored raw headers without re-import'
                              )}
                            >
                              {backfillingFormats
                                ? tr('Обновляю форматы…', 'Updating formats…')
                                : tr('Обновить форматы и бай-ины', 'Update formats & buy-ins')}
                            </button>
                          ) : null}
                        </>
                      )}
                    </div>
                  ) : null}
                </div>
              );
            });
            })()}
          </div>
        </div>
      ) : null}

      {/* TAB 2: Upload Journal + Ghost Rollback */}
      {tab === 'uploads' ? (() => {
        const uq = uploadSearch.trim().toLowerCase();
        const filteredUploads = uq
          ? uploads.filter((u) =>
              `#${u.upload_id} ${cleanPath(u.source_path)} ${u.rooms.map(roomLabel).join(' ')}`
                .toLowerCase()
                .includes(uq)
            )
          : uploads;
        return (
        <div className="pd-panel scroll-col">
          <div className="pd-panel-head" style={{ gap: 10, flexWrap: 'wrap' }}>
            <h3 className="pd-panel-title">
              {tr('Журнал заливок', 'Upload Journal')} ({fmtInt(filteredUploads.length)}
              {uq ? ` / ${fmtInt(uploads.length)}` : ''})
            </h3>
            {uploads.length > 5 || uploadSearch.trim() ? (
              <div style={{ position: 'relative', width: 250, maxWidth: '100%', display: 'flex', alignItems: 'center', marginLeft: 'auto' }}>
                <Search size={13} style={{ position: 'absolute', left: 9, color: 'var(--faint)', pointerEvents: 'none' }} />
                <input
                  className="pd-input xs"
                  data-testid="db-uploads-search"
                  style={{ width: '100%', paddingLeft: 28, height: 27 }}
                  value={uploadSearch}
                  onChange={(e) => setUploadSearch(e.target.value)}
                  placeholder={tr('Поиск заливки (путь, рум, #ID)…', 'Search uploads (path, room, #ID)…')}
                />
              </div>
            ) : null}
          </div>
          <div className="scroll-body">
            {uploads.length === 0 ? (
              <div className="pd-empty">{tr('В этой базе ещё нет заливок.', 'No uploads in this database yet.')}</div>
            ) : filteredUploads.length === 0 ? (
              <div className="pd-empty">{tr('По фильтру заливок не найдено.', 'No uploads match filter.')}</div>
            ) : (
              <div className="pd-table-wrap">
                <table className="pd-table">
                  <thead>
                    <tr>
                      <th>ID</th>
                      <th>{tr('Дата', 'Date')}</th>
                      <th>{tr('Источник', 'Source')}</th>
                      <th>{tr('Румы', 'Rooms')}</th>
                      <th className="num">{tr('Добавлено', 'Inserted')}</th>
                      <th className="num">{tr('Дубли', 'Dupes')}</th>
                      <th className="num">{tr('Доп. карт', 'Merged cards')}</th>
                      <th className="num">{tr('Карантин', 'Quarantine')}</th>
                      <th className="num">{tr('Действие', 'Action')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {filteredUploads.map((u) => {
                      const fullPath = cleanPath(u.source_path);
                      const roomsPretty = u.rooms.map(roomLabel).join(', ') || '--';
                      return (
                        <tr key={u.upload_id} style={u.tombstoned ? { opacity: 0.5 } : undefined}>
                          <td className="mono">#{u.upload_id}</td>
                          <td className="dim" style={{ whiteSpace: 'nowrap' }}>{fmtDateCompact(u.created_at)}</td>
                          <td title={fullPath} style={{ fontWeight: 550 }}>
                            {fileBasename(u.source_path)}
                          </td>
                          <td>{roomsPretty}</td>
                          <td className="num">{fmtInt(u.hands_inserted)}</td>
                          <td className="num">{fmtInt(u.hands_deduped)}</td>
                          <td className="num">{fmtInt(u.cards_merged)}</td>
                          <td className="num">{fmtInt(u.hands_quarantined)}</td>
                          <td className="num">
                            {u.tombstoned ? (
                              <span className="pd-badge">{tr('Откачена', 'Rolled back')}</span>
                            ) : (
                              <button
                                type="button"
                                className="pd-btn xs ghost-danger"
                                disabled={isJobRunning}
                                onClick={() => void handleRollback(u)}
                              >
                                <RotateCcw size={12} />
                                {tr('Откат', 'Rollback')}
                              </button>
                            )}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        </div>
        );
      })() : null}

      {/* TAB 3: Quarantine Inspector */}
      {tab === 'quarantine' ? (() => {
        const roomSet = Array.from(
          new Set(quarantine.map((q) => (q.room_hint || 'unknown').toLowerCase()))
        ).sort();
        const qq = quarantineSearch.trim().toLowerCase();
        const formattedItems = quarantine.map((q) => ({
          q,
          formattedReason: formatQuarantineReason(q.reason, lang, q.raw_snippet),
        }));
        const filteredQuarantine = formattedItems.filter(({ q, formattedReason }) => {
          const r = (q.room_hint || 'unknown').toLowerCase();
          if (quarantineRoomFilter && r !== quarantineRoomFilter) return false;
          if (!qq) return true;
          return (
            q.reason.toLowerCase().includes(qq) ||
            formattedReason.headline.toLowerCase().includes(qq) ||
            (formattedReason.technical || '').toLowerCase().includes(qq) ||
            roomLabel(r).toLowerCase().includes(qq) ||
            `#${q.upload_id}`.includes(qq) ||
            (q.raw_snippet || '').toLowerCase().includes(qq)
          );
        });
        const pageStart = quarantineTotal > 0 ? quarantineOffset + 1 : 0;
        const pageEnd = quarantineOffset + quarantine.length;
        const hasPrev = quarantineOffset > 0;
        const hasNext = quarantineOffset + quarantine.length < quarantineTotal;
        return (
        <div className="pd-panel scroll-col">
          <div className="pd-panel-head" style={{ gap: 8, flexWrap: 'wrap' }}>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
              <h3 className="pd-panel-title">
                <AlertTriangle size={15} style={{ color: 'var(--a-allin)' }} />
                {tr('Карантин раздач', 'Quarantined Hands')} ({fmtInt(quarantineTotal)})
              </h3>
              {quarantine.length > 0 && pageEnd >= pageStart && (quarantineTotal > quarantine.length || quarantineOffset > 0) ? (
                <span className="pd-badge gold" data-testid="quarantine-range-badge" style={{ fontSize: 11 }}>
                  {tr(
                    `Показано ${fmtInt(pageStart)}–${fmtInt(pageEnd)} из ${fmtInt(quarantineTotal)}`,
                    `Showing ${fmtInt(pageStart)}–${fmtInt(pageEnd)} of ${fmtInt(quarantineTotal)}`
                  )}
                </span>
              ) : null}
            </div>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', marginLeft: 'auto' }}>
              {quarantine.length > 0 ? (
                <>
                  <div style={{ position: 'relative', width: 200, display: 'flex', alignItems: 'center' }}>
                    <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                    <input
                      className="pd-input xs"
                      data-testid="quarantine-search"
                      style={{ width: '100%', paddingLeft: 24, height: 27 }}
                      value={quarantineSearch}
                      onChange={(e) => setQuarantineSearch(e.target.value)}
                      placeholder={tr('Причина, #заливка, текст…', 'Reason, #upload, text…')}
                    />
                  </div>
                  <PdSelect
                    size="xs"
                    ariaLabel={tr('Фильтр рума в карантине', 'Filter quarantine room')}
                    style={{ width: 135 }}
                    value={quarantineRoomFilter}
                    onChange={setQuarantineRoomFilter}
                    options={[
                      { value: '', label: tr('Все румы', 'All rooms') },
                      ...roomSet.map((r) => ({ value: r, label: roomLabel(r) })),
                    ]}
                  />
                </>
              ) : null}
              {quarantineTotal > QUARANTINE_PAGE_SIZE ? (
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                  <button
                    type="button"
                    className="pd-btn xs"
                    disabled={!hasPrev || quarantineLoading}
                    onClick={() => void loadQuarantinePage(Math.max(0, quarantineOffset - QUARANTINE_PAGE_SIZE))}
                  >
                    {tr('← Назад', '← Prev')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs"
                    disabled={!hasNext || quarantineLoading}
                    onClick={() => void loadQuarantinePage(quarantineOffset + QUARANTINE_PAGE_SIZE)}
                  >
                    {tr('Вперёд →', 'Next →')}
                  </button>
                </div>
              ) : null}
              {(() => {
                const liveUploads = uploads.filter((u) => !u.tombstoned);
                const confirmedHands = liveUploads.reduce((acc, u) => acc + u.hands_inserted, 0);
                const dedupedHands = liveUploads.reduce((acc, u) => acc + u.hands_deduped, 0);
                const jobWarnings = visibleJob?.warnings?.length ?? 0;
                return (
                  <span
                    className="dim"
                    data-testid="quarantine-reconcile-summary"
                    style={{ fontSize: 11.5, fontVariantNumeric: 'tabular-nums' }}
                    title={tr(
                      'Сверка по активным заливкам текущей базы: подтверждённые руки, дубликаты, карантин и предупреждения',
                      'Reconciliation across live uploads: confirmed hands, duplicates, quarantine, and import warnings'
                    )}
                  >
                    {tr(
                      `Сверка: подтверждено ${fmtInt(confirmedHands)} · дублей ${fmtInt(dedupedHands)} · карантин ${fmtInt(quarantineTotal)}${jobWarnings > 0 ? ` · предупреждений ${fmtInt(jobWarnings)}` : ''}`,
                      `Reconciled: ${fmtInt(confirmedHands)} saved · ${fmtInt(dedupedHands)} dupes · ${fmtInt(quarantineTotal)} quarantined${jobWarnings > 0 ? ` · ${fmtInt(jobWarnings)} warnings` : ''}`
                    )}
                  </span>
                );
              })()}
            </div>
          </div>
          <div className="scroll-body">
            {quarantine.length === 0 ? (
              <div className="pd-empty">{tr('Карантин пуст — проблемных раздач нет.', 'Quarantine is empty — no problematic hands.')}</div>
            ) : filteredQuarantine.length === 0 ? (
              <div className="pd-empty">{tr('На этой странице нет записей по выбранному фильтру.', 'No entries on this page match the filter.')}</div>
            ) : (
              <div style={{ display: 'grid', gap: 8 }}>
                {filteredQuarantine.map(({ q, formattedReason }) => {
                  const open = expandedQId === q.id;
                  return (
                    <div
                      key={q.id}
                      style={{
                        background: 'var(--panel-2)',
                        borderRadius: 10,
                        padding: '10px 12px',
                        display: 'grid',
                        gap: 6,
                      }}
                    >
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                        <div style={{ display: 'grid', gap: 2, minWidth: 0 }}>
                          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 7, flexWrap: 'wrap', minWidth: 0 }}>
                            <span className="pd-badge red">{roomLabel(q.room_hint || 'unknown')}</span>
                            <b style={{ fontSize: 13 }}>{formattedReason.headline}</b>
                          </div>
                          {formattedReason.technical ? (
                            <span className="mono dim" style={{ fontSize: 11 }}>
                              {formattedReason.technical}
                            </span>
                          ) : null}
                        </div>
                        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                          <span className="dim" style={{ fontSize: 12 }}>
                            {tr('заливка', 'upload')} #{q.upload_id} · {fmtDateCompact(q.created_at)}
                          </span>
                          <button
                            type="button"
                            className="pd-btn xs"
                            onClick={() => setExpandedQId(open ? null : q.id)}
                          >
                            {open ? tr('Скрыть текст', 'Hide raw') : tr('Сырой текст', 'Raw text')}
                          </button>
                        </div>
                      </div>
                      {open ? <pre className="console-out">{q.raw_snippet}</pre> : null}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>
        );
      })() : null}

      {/* TAB 4: Aliases (full width — toolbar inside AliasListPane owns Create & H2N3 Import) */}
      {tab === 'aliases' ? (
        <div className="pd-panel scroll-col" data-testid="db-aliases-fullwidth-pane">
          <div className="pd-panel-head">
            <h3 className="pd-panel-title">{tr('Сохранённые алиасы', 'Saved Aliases')} ({aliases.length})</h3>
          </div>
          <div className="scroll-body" style={{ display: 'flex', flexDirection: 'column' }}>
            <AliasListPane
              aliases={aliases}
              folders={aliasFolders}
              onEditAlias={(a) => {
                setEditingAlias(a);
                setAliasEditorOpen(true);
              }}
              onDetachAlias={
                onDetachSubject
                  ? (a) =>
                      onDetachSubject({
                        spec: { kind: 'alias', alias_id: a.alias_id },
                        label: a.name,
                        kindLabel: tr('Алиас', 'Alias'),
                        hands: a.total_hands,
                      })
                  : undefined
              }
              onCreateAlias={() => {
                setEditingAlias(null);
                setAliasEditorOpen(true);
              }}
              onOpenH2nImport={() => setH2nAliasImportOpen(true)}
              onDeleted={onSubjectsChanged}
              onNotify={onNotify}
            />
          </div>
        </div>
      ) : null}

      {/* TAB 5: Dynamic Cohorts */}
      {tab === 'cohorts' ? (
        <div className="split-2-wide">
          <div className="pd-panel scroll-col">
            <div className="pd-panel-head">
              <h3 className="pd-panel-title">
                <Users size={15} style={{ color: 'var(--accent)' }} />
                {tr('Создать динамическую когорту', 'Create Dynamic Cohort')}
              </h3>
            </div>
            <div className="scroll-body form-grid">
              <div className="form-row">
                <label>{tr('Название когорты', 'Cohort name')}</label>
                <input
                  className="pd-input"
                  value={cohortName}
                  onChange={(e) => setCohortName(e.target.value)}
                  placeholder={tr('Напр. Реги VPIP 20–30 (300+ рук)', 'e.g. Regs VPIP 20–30 (300+ hands)')}
                />
              </div>
              <div className="form-row">
                <label>{tr('Группа (необязат.)', 'Group (optional)')}</label>
                <input
                  className="pd-input"
                  list="cohort-create-folder-opts"
                  value={cohortFolder}
                  onChange={(e) => setCohortFolder(e.target.value)}
                  placeholder={tr('Напр. PS10 TOP', 'e.g. PS10 TOP')}
                />
                <datalist id="cohort-create-folder-opts">
                  {cohortFolders.map((f) => (
                    <option key={f} value={f} />
                  ))}
                </datalist>
              </div>
              <div className="form-row">
                <label>{tr('Минимум рук на игрока', 'Min hands per player')}</label>
                <input
                  className="pd-input"
                  type="number"
                  min={1}
                  style={!cohortMinHandsValid ? { borderColor: 'var(--a-allin)' } : undefined}
                  aria-invalid={!cohortMinHandsValid}
                  value={cohortMinHandsText}
                  onChange={(e) => setCohortMinHandsText(e.target.value)}
                />
              </div>

              <div className="sb-street-card">
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                  <span style={{ fontSize: 13, fontWeight: 700 }}>{tr('Условия отбора игроков (И)', 'Player filter conditions (AND)')}</span>
                  <button
                    type="button"
                    className="pd-btn xs"
                    onClick={() =>
                      setCohortConds((c) => [...c, { stat_id: 'PFR', op: '>=', value: 15, valueText: '15' }])
                    }
                  >
                    <Plus size={12} />
                    {tr('Условие', 'Condition')}
                  </button>
                </div>
                {cohortConds.map((c, idx) => {
                  const fallbackStatIds = ['VPIP', 'PFR', 'THREEBET', 'CBET_FLOP', 'WWSF', 'WTSD', 'WSD', 'BB_PER_100', 'EV_BB_PER_100', 'AFQ'];
                  const baseOpts =
                    catalog.length > 0
                      ? catalog.map((s) => ({
                          value: s.id,
                          label: s.description && s.description !== s.id ? `${s.id} — ${s.description}` : s.id,
                          selectedLabel: s.id,
                        }))
                      : fallbackStatIds.map((id) => ({ value: id, label: id, selectedLabel: id }));
                  const statOpts = baseOpts.some((o) => o.value === c.stat_id)
                    ? baseOpts
                    : [{ value: c.stat_id, label: c.stat_id, selectedLabel: c.stat_id }, ...baseOpts];
                  const condInvalid = cohortInvalidCondIndices.has(idx);
                  return (
                  <div key={idx} className="form-inline">
                    <div style={{ flex: '1 1 130px', minWidth: 0 }}>
                      <PdSelect<string>
                        size="sm"
                        fullWidth
                        searchable
                        testId={`cohort-cond-stat-${idx}`}
                        ariaLabel={tr('Стат условия когорты', 'Cohort condition stat')}
                        searchPlaceholder={tr('Поиск стата…', 'Search stat…')}
                        value={c.stat_id}
                        options={statOpts}
                        onChange={(val) =>
                          setCohortConds((prev) =>
                            prev.map((x, i) => (i === idx ? { ...x, stat_id: val } : x))
                          )
                        }
                      />
                    </div>
                    <PdSelect
                      ariaLabel={tr('Оператор условия когорты', 'Cohort condition operator')}
                      style={{ width: 58, flex: 'none' }}
                      value={c.op}
                      options={[
                        { value: '>=', label: '≥' },
                        { value: '<=', label: '≤' },
                        { value: '>', label: '>' },
                        { value: '<', label: '<' },
                      ]}
                      onChange={(val) =>
                        setCohortConds((prev) =>
                          prev.map((x, i) =>
                            i === idx ? { ...x, op: val as CohortCondition['op'] } : x
                          )
                        )
                      }
                    />
                    <input
                      className="pd-input"
                      type="number"
                      step="any"
                      style={{ width: 82, ...(condInvalid ? { borderColor: 'var(--a-allin)' } : {}) }}
                      aria-invalid={condInvalid}
                      value={c.valueText}
                      onChange={(e) => {
                        const raw = e.target.value;
                        const parsed = parseFloat(raw);
                        setCohortConds((prev) =>
                          prev.map((x, i) =>
                            i === idx
                              ? {
                                  ...x,
                                  valueText: raw,
                                  value: Number.isFinite(parsed) ? parsed : x.value,
                                }
                              : x
                          )
                        );
                      }}
                    />
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      onClick={() => setCohortConds((prev) => prev.filter((_, i) => i !== idx))}
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                  );
                })}
              </div>

              {(!cohortMinHandsValid || cohortInvalidCondIndices.size > 0) ? (
                <div style={{ fontSize: 12, color: 'var(--a-allin)' }} data-testid="cohort-validation-error">
                  {tr(
                    'Заполните корректные числа (минимум рук ≥ 1 и все пороги условий).',
                    'Enter valid numbers (min hands ≥ 1 and all condition thresholds).'
                  )}
                </div>
              ) : null}

              <button
                type="button"
                className="pd-btn gold"
                disabled={creatingCohort || !cohortFormValid}
                onClick={() => void handleCreateCohort()}
              >
                <Plus size={14} />
                {creatingCohort
                  ? tr('Расчёт и сохранение…', 'Computing & saving…')
                  : tr('Рассчитать и сохранить когорту', 'Compute & Save Cohort')}
              </button>
            </div>
          </div>

          <div className="pd-panel scroll-col">
            <div className="pd-panel-head">
              <h3 className="pd-panel-title">{tr('Сохранённые когорты', 'Saved Cohorts')} ({cohorts.length})</h3>
            </div>
            <div className="scroll-body" style={{ display: 'flex', flexDirection: 'column' }}>
              <CohortListPane
                cohorts={cohorts}
                folders={cohortFolders}
                onDetachCohort={
                  onDetachSubject
                    ? (c) =>
                        onDetachSubject({
                          spec: { kind: 'cohort', cohort_id: c.cohort_id },
                          label: c.name,
                          kindLabel: tr('Когорта', 'Cohort'),
                        })
                    : undefined
                }
                onChanged={async () => {
                  await loadOperationalData();
                  await onSubjectsChanged();
                }}
                onNotify={onNotify}
              />
            </div>
          </div>
        </div>
      ) : null}

      <AliasEditorModal
        open={aliasEditorOpen}
        onClose={() => setAliasEditorOpen(false)}
        dbKey={activeDbPath ?? ''}
        dbIdentity={activeDbPath ?? ''}
        editingAlias={editingAlias}
        existingFolders={aliasFolders}
        onNotify={onNotify}
        onSaved={async () => {
          await onSubjectsChanged();
        }}
      />

      <H2nAliasImportModal
        open={h2nAliasImportOpen}
        onClose={() => setH2nAliasImportOpen(false)}
        h2nConfigPath={h2nConfigPath}
        onChangeH2nConfigPath={onChangeH2nConfigPath}
        onImported={onSubjectsChanged}
        onNotify={onNotify}
      />

      <Modal
        open={compactTargetDb !== null}
        onClose={() => setCompactTargetDb(null)}
        title={
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <Layers size={16} style={{ color: 'var(--accent)' }} />
            <span>{tr('Переупаковать базу данных?', 'Compact database?')}</span>
          </span>
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm"
              onClick={() => setCompactTargetDb(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={startingCompact || isJobRunning}
              onClick={() => void handleConfirmCompact()}
            >
              <Layers size={13} />
              {tr('Запустить компакцию', 'Start compaction')}
            </button>
          </>
        }
      >
        {compactTargetDb ? (() => {
          const estAfter = Math.max(1, Math.ceil(compactTargetDb.total_hands / 500_000));
          return (
            <div style={{ display: 'grid', gap: 12 }}>
              <div
                style={{
                  background: 'var(--panel-2)',
                  border: '1px solid var(--line)',
                  borderRadius: 8,
                  padding: '10px 12px',
                  display: 'grid',
                  gap: 6,
                  fontSize: 12.5,
                }}
              >
                <div style={{ display: 'flex', alignItems: 'center', gap: 7 }}>
                  <Database size={14} style={{ color: 'var(--accent)', flex: 'none' }} />
                  <b>{compactTargetDb.name}</b>
                </div>
                <div style={{ display: 'flex', gap: 14, flexWrap: 'wrap', color: 'var(--dim)' }}>
                  <span>
                    {tr('Сегменты:', 'Segments:')}{' '}
                    <b style={{ color: 'var(--text)' }}>
                      {fmtInt(compactTargetDb.active_segments)} → ~{fmtInt(estAfter)}
                    </b>
                  </span>
                  <span>
                    {tr('Рук:', 'Hands:')}{' '}
                    <b style={{ color: 'var(--text)' }}>{fmtInt(compactTargetDb.total_hands)}</b>
                  </span>
                  <span>
                    {tr('На диске:', 'On disk:')}{' '}
                    <b style={{ color: 'var(--text)' }}>{fmtBytes(compactTargetDb.disk_bytes, lang)}</b>
                  </span>
                  {compactTargetDb.tombstoned_hands > 0 ? (
                    <span>
                      {tr('Очистит откаченных:', 'Will purge:')}{' '}
                      <b className="pos-val">{fmtInt(compactTargetDb.tombstoned_hands)}</b>
                    </span>
                  ) : null}
                </div>
              </div>
              <ul style={{ margin: 0, paddingLeft: 18, display: 'grid', gap: 6, fontSize: 12.5, lineHeight: 1.45, color: 'var(--dim)' }}>
                <li>
                  {tr(
                    'Все раздачи, статы, тексты, игроки и алиасы сохранятся 1 в 1.',
                    'All hands, stats, raw texts, players, and aliases remain 100% intact.'
                  )}
                </li>
                <li>
                  {tr(
                    `На время работы нужно ~${fmtBytes(compactTargetDb.disk_bytes, lang)} на диске; приложением можно пользоваться, а процесс безопасно остановить.`,
                    `Requires ~${fmtBytes(compactTargetDb.disk_bytes, lang)} temporary disk space; app stays responsive and compaction can be stopped safely.`
                  )}
                </li>
              </ul>
            </div>
          );
        })() : null}
      </Modal>

      <Modal
        open={deleteTargetDb !== null}
        onClose={() => {
          if (!deletingDb) setDeleteTargetDb(null);
        }}
        title={
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <Trash2 size={16} style={{ color: 'var(--a-allin)' }} />
            <span>{tr('Удалить базу данных?', 'Delete database?')}</span>
          </span>
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm"
              disabled={deletingDb}
              onClick={() => setDeleteTargetDb(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm danger"
              disabled={deletingDb || isJobRunning}
              onClick={() => void handleConfirmDeleteDb()}
            >
              <Trash2 size={13} />
              {deletingDb
                ? tr('Удаление…', 'Deleting…')
                : tr('Удалить навсегда', 'Delete permanently')}
            </button>
          </>
        }
      >
        {deleteTargetDb ? (
          <div style={{ display: 'grid', gap: 12 }}>
            <div style={{ fontSize: 13.5, lineHeight: 1.45, color: 'var(--text)' }}>
              {tr(
                'Папка базы данных и все загруженные в неё руки будут удалены с диска без возможности восстановления.',
                'The database folder and all hands stored in it will be permanently deleted from disk.'
              )}
            </div>
            <div
              style={{
                background: 'var(--panel-2)',
                border: '1px solid var(--line)',
                borderRadius: 8,
                padding: '10px 12px',
                display: 'grid',
                gap: 6,
                fontSize: 12.5,
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: 7 }}>
                <Database size={14} style={{ color: 'var(--accent)', flex: 'none' }} />
                <b>{deleteTargetDb.name}</b>
              </div>
              <div className="faint mono" style={{ fontSize: 11.5, wordBreak: 'break-all' }}>
                {cleanPath(deleteTargetDb.path)}
              </div>
              <div style={{ display: 'flex', gap: 16, flexWrap: 'wrap', color: 'var(--dim)', marginTop: 2 }}>
                <span>
                  {tr('Рук:', 'Hands:')} <b style={{ color: 'var(--text)' }}>{fmtInt(deleteTargetDb.total_hands)}</b>
                </span>
                <span>
                  {tr('На диске:', 'On disk:')}{' '}
                  <b style={{ color: 'var(--text)' }}>{fmtBytes(deleteTargetDb.disk_bytes, lang)}</b>
                </span>
              </div>
            </div>
          </div>
        ) : null}
      </Modal>

      {/* In-App Confirmation Modal (Rollback Upload / Delete Cohort) */}
      <Modal
        open={confirmModal != null}
        onClose={() => !confirmBusy && setConfirmModal(null)}
        title={
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <AlertTriangle size={16} style={{ color: 'var(--a-allin)' }} />
            <span>{confirmModal?.title ?? ''}</span>
          </span>
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn sm"
              disabled={confirmBusy}
              onClick={() => setConfirmModal(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn sm danger"
              disabled={confirmBusy}
              onClick={async () => {
                if (!confirmModal) return;
                setConfirmBusy(true);
                try {
                  await confirmModal.onConfirm();
                  setConfirmModal(null);
                } finally {
                  setConfirmBusy(false);
                }
              }}
            >
              {confirmBusy ? tr('Выполняю…', 'Working…') : (confirmModal?.confirmLabel ?? tr('Подтвердить', 'Confirm'))}
            </button>
          </>
        }
      >
        <div style={{ fontSize: 13.5, lineHeight: 1.48, color: 'var(--text)' }}>
          {confirmModal?.body ?? ''}
        </div>
      </Modal>
    </div>
  );
};
