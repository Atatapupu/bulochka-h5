import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Download,
  ExternalLink,
  Heart,
  Layers,
  Lock,
  Pencil,
  Plus,
  RotateCcw,
  Search,
  Sparkles,
  Store,
  Trash2,
  Upload,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaStatusDto,
  CatalogPopupItem,
  PopupCatalogGameFormat,
  PopupCatalogInstallResponse,
  PopupCatalogSort,
  PopupCatalogTableSize,
  PopupSummaryDto,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { fmtInt } from '../../utils/format';
import { getUiPref, setUiPref } from '../../utils/uiPrefs';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';

export type PopupCatalogModalMode = 'browse' | 'publish';

const AUTHOR_NAME_PREF_KEY = 'h2n5:catalog-author-name';

interface PopupCatalogModalProps {
  open: boolean;
  initialMode?: PopupCatalogModalMode;
  initialPublishPopupId?: number | null;
  localPopups: PopupSummaryDto[];
  activePopupId: number | null;
  bulochkaStatus?: BulochkaStatusDto | null;
  onOpenSettings?: () => void;
  onClose: () => void;
  onInstalled: (popupId: number, res: PopupCatalogInstallResponse) => void;
  onOpenInstalledPopup: (popupId: number) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

const FORMAT_OPTIONS_WRITE: Array<{ value: PopupCatalogGameFormat; ru: string; en: string }> = [
  { value: 'cash', ru: 'Кэш (NLH)', en: 'Cash (NLH)' },
  { value: 'mtt', ru: 'MTT / Турниры', en: 'MTT / Tournaments' },
  { value: 'plo', ru: 'PLO4 / 5 / 6', en: 'PLO4 / 5 / 6' },
  { value: 'spin', ru: 'Spin / BLAST', en: 'Spin / BLAST' },
  { value: 'other', ru: 'Универсальный', en: 'Universal / Other' },
];

const TABLE_SIZE_OPTIONS_WRITE: Array<{ value: PopupCatalogTableSize; ru: string; en: string }> = [
  { value: 'hu', ru: 'HU (2-max)', en: 'HU (2-max)' },
  { value: '6max', ru: '6-max', en: '6-max' },
  { value: '8max', ru: '8-max', en: '8-max' },
  { value: '9max', ru: '9-max / FR', en: '9-max / FR' },
  { value: 'other', ru: 'Любой стол', en: 'Any table size' },
];

function cleanPopupDisplayName(raw: string): string {
  return raw.replace(/^\[([^\]]+)\]\s*/, '').trim();
}

function fmtPackBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '—';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatGameFormatLabel(val: string, tr: (ru: string, en: string) => string): string {
  switch (val) {
    case 'cash':
      return 'Cash';
    case 'mtt':
      return 'MTT';
    case 'plo':
      return 'PLO';
    case 'spin':
      return 'Spin';
    default:
      return tr('Общий', 'Other');
  }
}

function formatTableSizeLabel(val: string, tr: (ru: string, en: string) => string): string {
  switch (val) {
    case 'hu':
      return 'HU';
    case '6max':
      return '6-max';
    case '8max':
      return '8-max';
    case '9max':
      return '9-max';
    default:
      return tr('Любой', 'Any');
  }
}

function normalizeWriteFormat(raw: string): PopupCatalogGameFormat {
  switch (raw) {
    case 'cash':
    case 'mtt':
    case 'plo':
    case 'spin':
    case 'other':
      return raw;
    default:
      return 'other';
  }
}

function normalizeWriteTableSize(raw: string): PopupCatalogTableSize {
  switch (raw) {
    case 'hu':
    case '6max':
    case '8max':
    case '9max':
    case 'other':
      return raw;
    default:
      return '6max';
  }
}

function parseTagInput(raw: string): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const part of raw.split(',')) {
    const clean = part.trim().toLowerCase();
    if (!clean) continue;
    if (seen.has(clean)) continue;
    seen.add(clean);
    out.push(clean);
    if (out.length >= 8) break;
  }
  return out;
}

export const PopupCatalogModal: React.FC<PopupCatalogModalProps> = ({
  open,
  initialMode = 'browse',
  initialPublishPopupId = null,
  localPopups,
  activePopupId,
  bulochkaStatus,
  onOpenSettings,
  onClose,
  onInstalled,
  onOpenInstalledPopup,
  onNotify,
}) => {
  const { tr } = useI18n();
  const trRef = useRef(tr);
  trRef.current = tr;

  const [viewMode, setViewMode] = useState<'browse' | 'publish' | 'edit'>('browse');
  const [scope, setScope] = useState<'all' | 'mine'>('all');
  const [searchInput, setSearchInput] = useState('');
  const [debouncedQuery, setDebouncedQuery] = useState('');
  const [gameFormat, setGameFormat] = useState<'all' | PopupCatalogGameFormat>('all');
  const [tableSize, setTableSize] = useState<'all' | PopupCatalogTableSize>('all');
  const [sort, setSort] = useState<PopupCatalogSort>('installs');

  const [items, setItems] = useState<CatalogPopupItem[]>([]);
  const [total, setTotal] = useState(0);
  const [hasMore, setHasMore] = useState(false);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [serverConnected, setServerConnected] = useState(false);
  const [installedLocalIds, setInstalledLocalIds] = useState<Record<string, number>>({});
  const [loading, setLoading] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  const [installingUid, setInstallingUid] = useState<string | null>(null);
  const [likingUid, setLikingUid] = useState<string | null>(null);
  const [confirmDeleteUid, setConfirmDeleteUid] = useState<string | null>(null);
  const [deletingUid, setDeletingUid] = useState<string | null>(null);

  // Publish / Edit Form State
  const [editingItem, setEditingItem] = useState<CatalogPopupItem | null>(null);
  const [formPopupId, setFormPopupId] = useState<number | null>(null);
  const [includeUpdatedPack, setIncludeUpdatedPack] = useState(false);
  const [formTitle, setFormTitle] = useState('');
  const [formDescription, setFormDescription] = useState('');
  const [formFormat, setFormFormat] = useState<PopupCatalogGameFormat>('cash');
  const [formTableSize, setFormTableSize] = useState<PopupCatalogTableSize>('6max');
  const [formTags, setFormTags] = useState('');
  const [formAuthorName, setFormAuthorName] = useState(() =>
    getUiPref<string>(AUTHOR_NAME_PREF_KEY, '')
  );
  const [formError, setFormError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const fetchSeqRef = useRef(0);
  const wasOpenRef = useRef(false);
  const effectiveConnected = Boolean(bulochkaStatus?.connected || serverConnected);

  // Debounce search query smoothly
  useEffect(() => {
    const id = window.setTimeout(() => {
      setDebouncedQuery(searchInput.trim());
    }, 240);
    return () => window.clearTimeout(id);
  }, [searchInput]);

  const initPublishForm = useCallback(
    (preferredPopupId?: number | null) => {
      const targetId =
        preferredPopupId ??
        activePopupId ??
        localPopups[0]?.popup_id ??
        null;
      const targetPopup = localPopups.find((p) => p.popup_id === targetId) ?? null;
      setEditingItem(null);
      setFormPopupId(targetPopup?.popup_id ?? null);
      setIncludeUpdatedPack(true);
      setFormTitle(targetPopup ? cleanPopupDisplayName(targetPopup.name).slice(0, 100) : '');
      setFormDescription('');
      setFormFormat('cash');
      setFormTableSize('6max');
      setFormTags('');
      setFormAuthorName((prev) => prev || getUiPref<string>(AUTHOR_NAME_PREF_KEY, ''));
      setFormError(null);
      setViewMode('publish');
    },
    [activePopupId, localPopups]
  );

  const openEditForm = useCallback(
    (item: CatalogPopupItem) => {
      const mappedLocal = installedLocalIds[item.popup_uid] ?? activePopupId ?? localPopups[0]?.popup_id ?? null;
      setEditingItem(item);
      setFormPopupId(mappedLocal);
      setIncludeUpdatedPack(false);
      setFormTitle(item.title);
      setFormDescription(item.description ?? '');
      setFormFormat(normalizeWriteFormat(item.game_format));
      setFormTableSize(normalizeWriteTableSize(item.table_size));
      setFormTags((item.tags ?? []).join(', '));
      setFormAuthorName(item.author_name || getUiPref<string>(AUTHOR_NAME_PREF_KEY, ''));
      setFormError(null);
      setViewMode('edit');
    },
    [activePopupId, installedLocalIds, localPopups]
  );

  // Initialize view only when transitioning open false -> true
  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      setConfirmDeleteUid(null);
      return;
    }
    if (wasOpenRef.current) return;
    wasOpenRef.current = true;
    setFormError(null);
    setConfirmDeleteUid(null);
    if (initialMode === 'publish') {
      initPublishForm(initialPublishPopupId);
    } else {
      setViewMode('browse');
    }
  }, [open, initialMode, initialPublishPopupId, initPublishForm]);

  const loadCatalog = useCallback(
    async (opts?: { append?: boolean; cursor?: string | null }) => {
      if (!open || viewMode !== 'browse') return;
      if (scope === 'mine' && !effectiveConnected) {
        setItems([]);
        setTotal(0);
        setHasMore(false);
        setNextCursor(null);
        setLoadError(null);
        setLoading(false);
        setLoadingMore(false);
        return;
      }

      const isAppend = Boolean(opts?.append && opts.cursor);
      const seq = ++fetchSeqRef.current;
      if (isAppend) {
        setLoadingMore(true);
      } else {
        setLoading(true);
        setLoadError(null);
      }

      try {
        const res = await api.listPopupCatalog({
          q: debouncedQuery || undefined,
          game_format: gameFormat,
          table_size: tableSize,
          sort,
          mine: scope === 'mine',
          cursor: isAppend ? opts?.cursor ?? undefined : undefined,
          limit: 24,
        });
        if (seq !== fetchSeqRef.current) return;
        setServerConnected(res.connected);
        setInstalledLocalIds(res.installed_local_ids ?? {});
        setTotal(res.total);
        setHasMore(res.has_more);
        setNextCursor(res.next_cursor ?? null);
        setItems((prev) => (isAppend ? [...prev, ...res.items] : res.items));
        setLoadError(null);
      } catch (err: unknown) {
        if (seq !== fetchSeqRef.current) return;
        const msg =
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось загрузить каталог попапов', 'Failed to load popup catalog');
        setLoadError(msg);
      } finally {
        if (seq === fetchSeqRef.current) {
          setLoading(false);
          setLoadingMore(false);
        }
      }
    },
    [
      open,
      viewMode,
      scope,
      effectiveConnected,
      debouncedQuery,
      gameFormat,
      tableSize,
      sort,
    ]
  );

  useEffect(() => {
    void loadCatalog();
  }, [loadCatalog]);

  const selectedLocalPopup = useMemo(
    () => localPopups.find((p) => p.popup_id === formPopupId) ?? null,
    [localPopups, formPopupId]
  );

  const selectedIsEncrypted = Boolean(
    selectedLocalPopup?.was_encrypted && (viewMode === 'publish' || includeUpdatedPack)
  );

  const handleInstall = async (item: CatalogPopupItem) => {
    setInstallingUid(item.popup_uid);
    try {
      const res = await api.installCatalogPopup(item.popup_uid);
      setInstalledLocalIds((prev) => ({ ...prev, [item.popup_uid]: res.popup_id }));
      setItems((prev) =>
        prev.map((it) =>
          it.popup_uid === item.popup_uid
            ? { ...it, installs_count: Math.max(it.installs_count, res.installs_count) }
            : it
        )
      );
      onNotify(
        'good',
        res.updated_existing
          ? tr(
              `Попап «${res.popup_name}» обновлён до v${res.version}`,
              `Updated "${res.popup_name}" to v${res.version}`
            )
          : res.custom_stats_imported > 0
            ? tr(
                `Установлен «${res.popup_name}» (+${res.custom_stats_imported} каст. статов)`,
                `Installed "${res.popup_name}" (+${res.custom_stats_imported} custom stats)`
              )
            : tr(`Попап «${res.popup_name}» установлен`, `Installed "${res.popup_name}"`)
      );
      onInstalled(res.popup_id, res);
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка установки попапа', 'Failed to install popup')
      );
    } finally {
      setInstallingUid(null);
    }
  };

  const handleToggleLike = async (item: CatalogPopupItem) => {
    if (!effectiveConnected) {
      onNotify(
        'info',
        tr(
          'Подключите бесплатный аккаунт bulochka.gg в Настройках, чтобы оценивать попапы',
          'Connect a free bulochka.gg account in Settings to like popups'
        )
      );
      return;
    }
    const nextLiked = !item.liked_by_me;
    setLikingUid(item.popup_uid);
    try {
      const res = await api.likeCatalogPopup(item.popup_uid, nextLiked);
      setItems((prev) =>
        prev.map((it) =>
          it.popup_uid === item.popup_uid
            ? { ...it, liked_by_me: res.liked, likes_count: res.likes_count }
            : it
        )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось поставить лайк', 'Failed to toggle like')
      );
    } finally {
      setLikingUid(null);
    }
  };

  const handleDelete = async (item: CatalogPopupItem) => {
    setDeletingUid(item.popup_uid);
    try {
      await api.deleteCatalogPopup(item.popup_uid);
      setItems((prev) => prev.filter((it) => it.popup_uid !== item.popup_uid));
      setTotal((t) => Math.max(0, t - 1));
      setInstalledLocalIds((prev) => {
        const next = { ...prev };
        delete next[item.popup_uid];
        return next;
      });
      setConfirmDeleteUid(null);
      onNotify(
        'good',
        tr(
          `Публикация «${item.title}» удалена (локальная копия сохранена)`,
          `Removed "${item.title}" from catalog (local copy kept)`
        )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось удалить публикацию', 'Failed to delete popup')
      );
    } finally {
      setDeletingUid(null);
    }
  };

  const handleSubmitForm = async (e: React.FormEvent) => {
    e.preventDefault();
    setFormError(null);

    const titleClean = formTitle.trim();
    if (titleClean.length < 3 || titleClean.length > 100) {
      setFormError(
        tr('Название должно быть от 3 до 100 символов.', 'Title must be between 3 and 100 characters.')
      );
      return;
    }
    const descClean = formDescription.trim();
    if (descClean.length > 1000) {
      setFormError(tr('Описание не длиннее 1000 символов.', 'Description max 1000 characters.'));
      return;
    }
    const authorClean = formAuthorName.trim();
    if (authorClean.length < 2 || authorClean.length > 40) {
      setFormError(
        tr(
          'Укажите публичный ник автора (от 2 до 40 символов).',
          'Enter a public author name (2 to 40 characters).'
        )
      );
      return;
    }
    const parsedTags = parseTagInput(formTags);
    for (const tg of parsedTags) {
      if (tg.length > 24) {
        setFormError(
          tr(`Тег «${tg}» длиннее 24 символов.`, `Tag "${tg}" exceeds 24 characters.`)
        );
        return;
      }
    }

    if (viewMode === 'publish' && formPopupId == null) {
      setFormError(tr('Выберите локальный попап для публикации.', 'Select a local popup to publish.'));
      return;
    }
    if (selectedIsEncrypted) {
      setFormError(
        tr(
          'Зашифрованные коммерческие попапы H2N3 нельзя публиковать в открытый каталог.',
          'Encrypted commercial H2N3 popups cannot be published to the public catalog.'
        )
      );
      return;
    }

    setSubmitting(true);
    setUiPref(AUTHOR_NAME_PREF_KEY, authorClean);
    try {
      if (viewMode === 'edit' && editingItem) {
        const res = await api.updateCatalogPopup(editingItem.popup_uid, {
          popup_id: includeUpdatedPack && formPopupId != null ? formPopupId : undefined,
          title: titleClean,
          description: descClean,
          game_format: formFormat,
          table_size: formTableSize,
          tags: parsedTags,
          author_name: authorClean,
        });
        setItems((prev) =>
          prev.map((it) => (it.popup_uid === editingItem.popup_uid ? res.item : it))
        );
        onNotify(
          'good',
          tr(
            `Публикация «${res.item.title}» обновлена (v${res.item.version})`,
            `Updated "${res.item.title}" (v${res.item.version})`
          )
        );
        setViewMode('browse');
      } else if (formPopupId != null) {
        const res = await api.publishPopupToCatalog({
          popup_id: formPopupId,
          title: titleClean,
          description: descClean,
          game_format: formFormat,
          table_size: formTableSize,
          tags: parsedTags,
          author_name: authorClean,
        });
        setInstalledLocalIds((prev) => ({ ...prev, [res.item.popup_uid]: formPopupId }));
        onNotify(
          'good',
          tr(`Попап «${res.item.title}» опубликован в каталог!`, `Published "${res.item.title}" to catalog!`)
        );
        setScope('mine');
        setViewMode('browse');
      }
    } catch (err: unknown) {
      setFormError(
        err instanceof Error ? err.message : tr('Не удалось сохранить публикацию', 'Failed to save publication')
      );
    } finally {
      setSubmitting(false);
    }
  };

  const openSettingsPrompt = () => {
    onClose();
    onOpenSettings?.();
  };

  const renderConnectBox = (reason: string) => (
    <div className="pop-cat-empty-box">
      <Sparkles size={22} style={{ color: 'var(--accent)' }} />
      <div className="pop-cat-empty-title">
        {tr('Нужен бесплатный аккаунт bulochka.gg', 'Free bulochka.gg Account Required')}
      </div>
      <div className="pop-cat-empty-desc">{reason}</div>
      {onOpenSettings ? (
        <button type="button" className="pd-btn sm gold" onClick={openSettingsPrompt}>
          <ExternalLink size={13} />
          {tr('Открыть настройки bulochka.gg', 'Open bulochka.gg Settings')}
        </button>
      ) : null}
    </div>
  );

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="xl"
      noBodyPadding
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <Store size={16} style={{ color: 'var(--accent)' }} />
          <span>{tr('Каталог бесплатных попапов', 'Free Community Popup Catalog')}</span>
          <span className="pd-badge gold">Free</span>
        </span>
      }
    >
      <div className="pop-cat-shell">
        <div className="pop-cat-topbar">
          <div className="pop-cat-tabs">
            {viewMode === 'browse' ? (
              <>
                <button
                  type="button"
                  className={`pd-chip${scope === 'all' ? ' is-active' : ''}`}
                  aria-pressed={scope === 'all'}
                  onClick={() => setScope('all')}
                >
                  {tr('Все попапы', 'All Popups')}
                  {scope === 'all' && total > 0 ? (
                    <span className="pop-cat-chip-num">{fmtInt(total)}</span>
                  ) : null}
                </button>
                <button
                  type="button"
                  className={`pd-chip${scope === 'mine' ? ' is-active' : ''}`}
                  aria-pressed={scope === 'mine'}
                  onClick={() => setScope('mine')}
                >
                  {tr('Мои публикации', 'My Publications')}
                </button>
              </>
            ) : (
              <button
                type="button"
                className="pd-btn sm"
                onClick={() => setViewMode('browse')}
              >
                <RotateCcw size={13} />
                {tr('Назад к каталогу', 'Back to Catalog')}
              </button>
            )}
          </div>

          <div className="pop-cat-topbar-right">
            <span className="pop-cat-free-note">
              {tr('0 списаний · Обмен 100% бесплатный', '0 hands spent · 100% free sharing')}
            </span>
            {viewMode === 'browse' ? (
              <button
                type="button"
                className="pd-btn sm gold"
                onClick={() => initPublishForm(activePopupId)}
              >
                <Upload size={13} />
                {tr('Опубликовать попап', 'Publish Popup')}
              </button>
            ) : null}
          </div>
        </div>

        {viewMode === 'browse' ? (
          <>
            <div className="pop-cat-filters">
              <div className="pop-cat-search-wrap">
                <Search size={13} className="pop-cat-search-icon" />
                <input
                  type="text"
                  className="pd-input pop-cat-search-input"
                  value={searchInput}
                  onChange={(e) => setSearchInput(e.target.value)}
                  placeholder={tr(
                    'Поиск по названию, автору, вкладкам или тегам…',
                    'Search title, author, tabs, or tags…'
                  )}
                />
              </div>

              <PdSelect
                className="pop-cat-select"
                ariaLabel={tr('Формат игры', 'Game format')}
                value={gameFormat}
                options={[
                  { value: 'all', label: tr('Все форматы', 'All Formats') },
                  ...FORMAT_OPTIONS_WRITE.map((opt) => ({
                    value: opt.value,
                    label: tr(opt.ru, opt.en),
                  })),
                ]}
                onChange={(v) => setGameFormat(v as 'all' | PopupCatalogGameFormat)}
              />

              <PdSelect
                className="pop-cat-select"
                ariaLabel={tr('Размер стола', 'Table size')}
                value={tableSize}
                options={[
                  { value: 'all', label: tr('Все столы', 'All Tables') },
                  ...TABLE_SIZE_OPTIONS_WRITE.map((opt) => ({
                    value: opt.value,
                    label: tr(opt.ru, opt.en),
                  })),
                ]}
                onChange={(v) => setTableSize(v as 'all' | PopupCatalogTableSize)}
              />

              <div className="pop-cat-sort-pills" role="group" aria-label={tr('Сортировка', 'Sort')}>
                <button
                  type="button"
                  className="pd-chip"
                  aria-pressed={sort === 'installs'}
                  onClick={() => setSort('installs')}
                >
                  {tr('По установкам', 'Most Installed')}
                </button>
                <button
                  type="button"
                  className="pd-chip"
                  aria-pressed={sort === 'rating'}
                  onClick={() => setSort('rating')}
                >
                  {tr('По рейтингу', 'Top Rated')}
                </button>
                <button
                  type="button"
                  className="pd-chip"
                  aria-pressed={sort === 'newest'}
                  onClick={() => setSort('newest')}
                >
                  {tr('Новые', 'Newest')}
                </button>
              </div>
            </div>

            <div className="pop-cat-body">
              {scope === 'mine' && !effectiveConnected ? (
                renderConnectBox(
                  tr(
                    'Здесь будут отображаться ваши опубликованные попапы для обновления версий и удаления.',
                    'Your published popups appear here so you can update versions or remove them.'
                  )
                )
              ) : loading && items.length === 0 ? (
                <div className="pop-cat-empty-box">
                  <div className="pop-cat-empty-desc">
                    {tr('Загрузка каталога попапов…', 'Loading popup catalog…')}
                  </div>
                </div>
              ) : loadError ? (
                <div className="pop-cat-empty-box">
                  <div className="pop-cat-error-text">{loadError}</div>
                  <button
                    type="button"
                    className="pd-btn sm gold"
                    onClick={() => void loadCatalog()}
                  >
                    <RotateCcw size={13} />
                    {tr('Повторить', 'Retry')}
                  </button>
                </div>
              ) : items.length === 0 ? (
                <div className="pop-cat-empty-box">
                  <Store size={22} style={{ color: 'var(--dim)' }} />
                  <div className="pop-cat-empty-title">
                    {scope === 'mine'
                      ? tr('У вас пока нет публикаций', 'You have not published any popups yet')
                      : tr('Попапы по фильтрам не найдены', 'No matching popups found')}
                  </div>
                  <div className="pop-cat-empty-desc">
                    {scope === 'mine'
                      ? tr(
                          'Соберите попап в редакторе и поделитесь им с сообществом в один клик.',
                          'Build a popup in the editor and share it with the community in one click.'
                        )
                      : tr(
                          'Попробуйте сбросить фильтры или опубликуйте свой первый попап.',
                          'Try clearing filters or publish the first popup.'
                        )}
                  </div>
                  <button
                    type="button"
                    className="pd-btn sm gold"
                    onClick={() => initPublishForm(activePopupId)}
                  >
                    <Plus size={13} />
                    {tr('Опубликовать попап', 'Publish Popup')}
                  </button>
                </div>
              ) : (
                <>
                  <div className="pop-cat-grid">
                    {items.map((item) => {
                      const localPid = installedLocalIds[item.popup_uid];
                      const isInstalled = localPid != null;
                      const isInstalling = installingUid === item.popup_uid;
                      const isLiking = likingUid === item.popup_uid;
                      const isConfirmDel = confirmDeleteUid === item.popup_uid;
                      const isDeleting = deletingUid === item.popup_uid;
                      const extraTabs = Math.max(0, (item.page_titles?.length ?? 0) - 5);

                      return (
                        <article key={item.popup_uid} className="pop-cat-card">
                          <div className="pop-cat-card-head">
                            <div className="pop-cat-card-title-row">
                              <h3 className="pop-cat-card-title" title={item.title}>
                                {item.title}
                              </h3>
                              <span className="pop-cat-ver-badge">v{item.version}</span>
                            </div>
                            <div className="pop-cat-card-badges">
                              <span className="pd-badge">
                                {formatGameFormatLabel(item.game_format, tr)}
                              </span>
                              <span className="pd-badge">
                                {formatTableSizeLabel(item.table_size, tr)}
                              </span>
                              {item.is_mine ? (
                                <span className="pd-badge gold">{tr('Моё', 'Mine')}</span>
                              ) : null}
                              {isInstalled ? (
                                <span className="pd-badge green">
                                  <Check size={10} />
                                  {tr('Установлен', 'Installed')}
                                </span>
                              ) : null}
                            </div>
                          </div>

                          <div className="pop-cat-card-author">
                            {tr('Автор:', 'By')} <b>{item.author_name}</b>
                          </div>

                          {item.description ? (
                            <p className="pop-cat-card-desc">{item.description}</p>
                          ) : null}

                          {item.page_titles && item.page_titles.length > 0 ? (
                            <div className="pop-cat-pill-row" title={item.page_titles.join(' · ')}>
                              {item.page_titles.slice(0, 5).map((pt, idx) => (
                                <span key={`${item.popup_uid}-pt-${idx}`} className="pop-cat-page-pill">
                                  {pt}
                                </span>
                              ))}
                              {extraTabs > 0 ? (
                                <span className="pop-cat-page-pill is-muted">+{extraTabs}</span>
                              ) : null}
                            </div>
                          ) : null}

                          {item.tags && item.tags.length > 0 ? (
                            <div className="pop-cat-pill-row">
                              {item.tags.map((tg) => (
                                <span key={`${item.popup_uid}-tg-${tg}`} className="pop-cat-tag-pill">
                                  #{tg}
                                </span>
                              ))}
                            </div>
                          ) : null}

                          <div className="pop-cat-card-stats">
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                              <Layers size={12} />
                              {fmtInt(item.pages_count)} {tr('вкл.', 'tabs')} ·{' '}
                              {fmtInt(item.stats_count)} {tr('статов', 'stats')}
                              {item.custom_stats_count > 0
                                ? ` · +${fmtInt(item.custom_stats_count)} ${tr('каст.', 'custom')}`
                                : ''}
                            </span>
                            <span>{fmtPackBytes(item.pack_size_bytes)}</span>
                          </div>

                          <div className="pop-cat-card-foot">
                            <div className="pop-cat-card-metrics">
                              <span
                                className="pop-cat-metric"
                                title={tr('Уникальные установки', 'Unique installs')}
                              >
                                <Download size={13} />
                                <span>{fmtInt(item.installs_count)}</span>
                              </span>
                              <button
                                type="button"
                                className={`pop-cat-like-btn${item.liked_by_me ? ' is-liked' : ''}`}
                                disabled={isLiking}
                                onClick={() => void handleToggleLike(item)}
                                title={
                                  item.liked_by_me
                                    ? tr('Убрать лайк', 'Unlike')
                                    : tr('Поставить лайк', 'Like')
                                }
                              >
                                <Heart
                                  size={13}
                                  fill={item.liked_by_me ? 'currentColor' : 'none'}
                                />
                                <span>{fmtInt(item.likes_count)}</span>
                              </button>
                            </div>

                            <div className="pop-cat-card-actions">
                              {item.is_mine ? (
                                isConfirmDel ? (
                                  <>
                                    <button
                                      type="button"
                                      className="pd-btn xs danger"
                                      disabled={isDeleting}
                                      onClick={() => void handleDelete(item)}
                                    >
                                      {isDeleting ? '…' : tr('Удалить', 'Delete')}
                                    </button>
                                    <button
                                      type="button"
                                      className="pd-btn xs ghost"
                                      disabled={isDeleting}
                                      onClick={() => setConfirmDeleteUid(null)}
                                    >
                                      {tr('Отмена', 'Cancel')}
                                    </button>
                                  </>
                                ) : (
                                  <>
                                    <button
                                      type="button"
                                      className="pd-btn xs ghost"
                                      onClick={() => openEditForm(item)}
                                      title={tr('Редактировать или обновить версию', 'Edit or update version')}
                                    >
                                      <Pencil size={12} />
                                    </button>
                                    <button
                                      type="button"
                                      className="pd-btn xs ghost"
                                      onClick={() => setConfirmDeleteUid(item.popup_uid)}
                                      title={tr('Удалить из каталога', 'Delete from catalog')}
                                    >
                                      <Trash2 size={12} />
                                    </button>
                                  </>
                                )
                              ) : null}

                              {isInstalled && localPid != null ? (
                                <button
                                  type="button"
                                  className="pd-btn sm"
                                  onClick={() => onOpenInstalledPopup(localPid)}
                                >
                                  {tr('Открыть', 'Open')}
                                </button>
                              ) : null}

                              <button
                                type="button"
                                className={isInstalled ? 'pd-btn sm' : 'pd-btn sm gold'}
                                disabled={isInstalling}
                                onClick={() => void handleInstall(item)}
                              >
                                <Download size={13} />
                                {isInstalling
                                  ? tr('Установка…', 'Installing…')
                                  : isInstalled
                                    ? tr('Обновить', 'Update')
                                    : tr('Установить', 'Install')}
                              </button>
                            </div>
                          </div>
                        </article>
                      );
                    })}
                  </div>

                  {hasMore && nextCursor ? (
                    <div className="pop-cat-load-more">
                      <button
                        type="button"
                        className="pd-btn sm"
                        disabled={loadingMore}
                        onClick={() => void loadCatalog({ append: true, cursor: nextCursor })}
                      >
                        {loadingMore
                          ? tr('Загрузка…', 'Loading…')
                          : tr('Загрузить ещё', 'Load More')}
                      </button>
                    </div>
                  ) : null}
                </>
              )}
            </div>
          </>
        ) : !effectiveConnected ? (
          <div className="pop-cat-body">
            {renderConnectBox(
              tr(
                'Чтобы опубликовать попап в бесплатный каталог и управлять обновлениями версий, подключите бесплатный аккаунт bulochka.gg.',
                'Connect a free bulochka.gg account in Settings to publish popups and manage version updates.'
              )
            )}
          </div>
        ) : (
          <div className="pop-cat-body">
            <form className="pop-cat-form" onSubmit={(e) => void handleSubmitForm(e)}>
              <div className="pop-cat-form-head">
                <h3>
                  {viewMode === 'edit' && editingItem
                    ? tr(
                        `Редактирование «${editingItem.title}» (v${editingItem.version})`,
                        `Edit "${editingItem.title}" (v${editingItem.version})`
                      )
                    : tr('Опубликовать попап в бесплатный каталог', 'Publish Popup to Free Catalog')}
                </h3>
                <p>
                  {tr(
                    'Загруженный попап вместе со всеми вложенными кастомными статами станет бесплатно доступен другим игрокам. Алиасы, скрипты и пороги сайзингов не передаются.',
                    'Your popup and its referenced custom stats will be shared for free. Player aliases, scripts, and global sizing presets are never uploaded.'
                  )}
                </p>
              </div>

              {viewMode === 'edit' && editingItem ? (
                <label className="pop-cat-check-row">
                  <input
                    type="checkbox"
                    checked={includeUpdatedPack}
                    onChange={(e) => setIncludeUpdatedPack(e.target.checked)}
                  />
                  <span>
                    {tr(
                      `Загрузить обновлённую структуру попапа из локальной версии (v${editingItem.version} → v${editingItem.version + 1})`,
                      `Upload updated popup layout from local copy (v${editingItem.version} → v${editingItem.version + 1})`
                    )}
                  </span>
                </label>
              ) : null}

              {(viewMode === 'publish' || includeUpdatedPack) && (
                <div className="pop-cat-field">
                  <label htmlFor="pop-cat-local-select">
                    {tr('Локальный попап', 'Local Popup')}
                  </label>
                  <PdSelect
                    id="pop-cat-local-select"
                    fullWidth
                    ariaLabel={tr('Локальный попап', 'Local Popup')}
                    value={formPopupId != null ? String(formPopupId) : ''}
                    options={
                      localPopups.length === 0
                        ? [{ value: '', label: tr('Нет локальных попапов', 'No local popups') }]
                        : localPopups.map((p) => ({
                            value: String(p.popup_id),
                            label: `${cleanPopupDisplayName(p.name)} (${p.page_count} ${tr('вкл.', 'tabs')})${
                              p.was_encrypted ? ` 🔒 [${tr('зашифрован H2N3', 'encrypted H2N3')}]` : ''
                            }`,
                          }))
                    }
                    onChange={(val) => {
                      const nextId = val ? Number(val) : NaN;
                      const prevPopup = localPopups.find((p) => p.popup_id === formPopupId);
                      const nextPopup = localPopups.find((p) => p.popup_id === nextId) ?? null;
                      setFormPopupId(Number.isFinite(nextId) ? nextId : null);
                      if (
                        viewMode === 'publish' &&
                        nextPopup &&
                        (!formTitle.trim() ||
                          (prevPopup &&
                            formTitle.trim() === cleanPopupDisplayName(prevPopup.name)))
                      ) {
                        setFormTitle(cleanPopupDisplayName(nextPopup.name).slice(0, 100));
                      }
                    }}
                  />
                </div>
              )}

              {selectedIsEncrypted ? (
                <div className="pop-cat-warn-banner">
                  <Lock size={14} style={{ flex: 'none' }} />
                  <span>
                    {tr(
                      'Зашифрованные коммерческие попапы Hand2Note 3 нельзя публиковать в открытый каталог.',
                      'Encrypted commercial Hand2Note 3 popups cannot be published to the public catalog.'
                    )}
                  </span>
                </div>
              ) : null}

              <div className="pop-cat-form-row2">
                <div className="pop-cat-field">
                  <label htmlFor="pop-cat-title">
                    {tr('Название в каталоге (3–100 симв.) *', 'Catalog Title (3–100 chars) *')}
                  </label>
                  <input
                    id="pop-cat-title"
                    type="text"
                    className="pd-input"
                    maxLength={100}
                    required
                    value={formTitle}
                    onChange={(e) => setFormTitle(e.target.value)}
                    placeholder={tr('Например: MTT Exploit 8-max', 'e.g. MTT Exploit 8-max')}
                  />
                </div>

                <div className="pop-cat-field">
                  <label htmlFor="pop-cat-author">
                    {tr('Публичное имя автора (2–40 симв.) *', 'Public Author Name (2–40 chars) *')}
                  </label>
                  <input
                    id="pop-cat-author"
                    type="text"
                    className="pd-input"
                    maxLength={40}
                    required
                    value={formAuthorName}
                    onChange={(e) => setFormAuthorName(e.target.value)}
                    placeholder={tr('Ваш ник или название пака', 'Your public nickname or studio')}
                  />
                </div>
              </div>

              <div className="pop-cat-form-row2">
                <div className="pop-cat-field">
                  <label htmlFor="pop-cat-format">{tr('Формат игры', 'Game Format')}</label>
                  <PdSelect
                    id="pop-cat-format"
                    fullWidth
                    ariaLabel={tr('Формат игры', 'Game Format')}
                    value={formFormat}
                    options={FORMAT_OPTIONS_WRITE.map((opt) => ({
                      value: opt.value,
                      label: tr(opt.ru, opt.en),
                    }))}
                    onChange={(val) => setFormFormat(val as PopupCatalogGameFormat)}
                  />
                </div>

                <div className="pop-cat-field">
                  <label htmlFor="pop-cat-table-size">{tr('Размер стола', 'Table Size')}</label>
                  <PdSelect
                    id="pop-cat-table-size"
                    fullWidth
                    ariaLabel={tr('Размер стола', 'Table Size')}
                    value={formTableSize}
                    options={TABLE_SIZE_OPTIONS_WRITE.map((opt) => ({
                      value: opt.value,
                      label: tr(opt.ru, opt.en),
                    }))}
                    onChange={(val) => setFormTableSize(val as PopupCatalogTableSize)}
                  />
                </div>
              </div>

              <div className="pop-cat-field">
                <label htmlFor="pop-cat-tags">
                  {tr('Теги через запятую (до 8)', 'Tags, comma-separated (up to 8)')}
                </label>
                <input
                  id="pop-cat-tags"
                  type="text"
                  className="pd-input"
                  value={formTags}
                  onChange={(e) => setFormTags(e.target.value)}
                  placeholder="mtt, 3bet, postflop, river"
                />
              </div>

              <div className="pop-cat-field">
                <label htmlFor="pop-cat-desc">
                  {tr('Краткое описание (до 1000 симв.)', 'Description (up to 1000 chars)')}
                </label>
                <textarea
                  id="pop-cat-desc"
                  className="pd-input pop-cat-textarea"
                  rows={3}
                  maxLength={1000}
                  value={formDescription}
                  onChange={(e) => setFormDescription(e.target.value)}
                  placeholder={tr(
                    'Для каких лимитов, спотов и задач подходит этот попап…',
                    'Describe stakes, spots, and focus of this popup…'
                  )}
                />
              </div>

              {formError ? <div className="pop-cat-form-error">{formError}</div> : null}

              <div className="pop-cat-form-actions">
                <button
                  type="button"
                  className="pd-btn sm ghost"
                  disabled={submitting}
                  onClick={() => setViewMode('browse')}
                >
                  {tr('Отмена', 'Cancel')}
                </button>
                <button
                  type="submit"
                  className="pd-btn sm gold"
                  disabled={submitting || selectedIsEncrypted || (viewMode === 'publish' && formPopupId == null)}
                >
                  <Upload size={13} />
                  {submitting
                    ? tr('Публикация…', 'Saving…')
                    : viewMode === 'edit'
                      ? tr('Сохранить изменения', 'Save Changes')
                      : tr('Опубликовать в каталог', 'Publish to Catalog')}
                </button>
              </div>
            </form>
          </div>
        )}
      </div>
    </Modal>
  );
};
