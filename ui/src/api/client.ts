/* ============================================================================
 * PokerDesk Typed HTTP API Client (matched 100% to docs/API-CONTRACT.md)
 * ============================================================================ */

import { getActiveUiLang } from '../i18n';
import type {
  AddStatToPopupRequest,
  AddStatToPopupResponse,
  AliasDto,
  AliasImportH2nResponse,
  AliasMemberDto,
  AntiFraudPortraitResponse,
  AntiFraudProfileSummary,
  AntiFraudRunResponse,
  AntiFraudSimilarityResponse,
  AutoImportFolderConfig,
  AutoImportScanNowResponse,
  AutoImportStatusResponse,
  BackfillFormatsBuyinsResponse,
  BackfillTournamentsResponse,
  BatchDeleteAliasesResponse,
  BulochkaBadgeRecord,
  BulochkaEvaluateHandResponse,
  BulochkaCabinetState,
  BulochkaHandAskRecord,
  BulochkaHandStateResponse,
  BulochkaStatusDto,
  BulochkaStudySetRecord,
  BulochkaUploadRecord,
  CloudStudySyncResponse,
  SyncCabinetResponse,
  CohortDto,
  CohortRule,
  CompactJobStartResponse,
  CompactJobStatus,
  CompactReport,
  CustomStatDto,
  DatabaseInfo,
  DatabasesResponse,
  DeleteStarredFolderResponse,
  DetectedRoomFolderDto,
  ExportConfigResponse,
  ExportHandsFilterRequest,
  ExportHandsPreviewResponse,
  ExportHandsStartRequest,
  ExportJobStatusDto,
  FilterSpec,
  GlobalSettingsDto,
  H2nImportResponse,
  H2nScanResponse,
  HandDetailResponse,
  HandPreviewItemDto,
  HealthResponse,
  ImportConfigResponse,
  ImportJobStartResponse,
  ImportJobStatus,
  ImportReceipt,
  ListStudySetsResponse,
  ListVychitkaMistakesResponse,
  MoveStarredHandsResponse,
  PlayerGraphResponse,
  PlayerMarkDto,
  PlayerMarkKind,
  PlayersResponse,
  PopupCatalogDeleteResponse,
  PopupCatalogInstallResponse,
  PopupCatalogItemResponse,
  PopupCatalogLikeResponse,
  PopupCatalogListResponse,
  PopupCatalogPublishRequest,
  PopupCatalogSort,
  PopupCatalogUpdateRequest,
  PopupConflictPolicy,
  PopupDetailDto,
  PopupEvaluateResponse,
  PopupStatsSearchResponse,
  GlobalPopupStatsSearchResponse,
  PopupSummaryDto,
  RawPopupLayout,
  RawPopupResponse,
  UpsertPopupRequest,
  UpsertPopupResponse,
  PortableResearchReport,
  PotBucketDrill,
  PotHandsPageResult,
  PotsReportHandUidsResponse,
  PotHandsSort,
  PotsReportRequest,
  PotsReportResponse,
  PotTopHand,
  QuarantineResponse,
  ResearchCompareRequest,
  ResearchCompareResponse,
  ResearchFolderScope,
  ResearchFoldersResponse,
  ResearchPresetCodeResponse,
  ResearchPresetDto,
  ResearchRunDetail,
  ResearchRunSummary,
  SaveResearchRunRequest,
  ScanH2nAliasesResponse,
  ScriptRunResponse,
  SizingBucketsConfig,
  SpinAnalyticsReport,
  SpinReportRequest,
  StartBrowserAuthResponse,
  StartStudySetRequest,
  StartStudySetResponse,
  StartVychitkaResponse,
  StarredFolderMutationResponse,
  StarredFoldersListResponse,
  StarredHandIdsResponse,
  StarredHandUpsertResponse,
  StarredHandsListResponse,
  StarredHandsRawResponse,
  StatCatalogResponse,
  StatsInspectRequest,
  StatsInspectResponse,
  StatsPreviewRequest,
  StatsPreviewResponse,
  StudyFoldersResponse,
  StudySetDetailResponse,
  StudySetPreviewRequest,
  StudySetPreviewResponse,
  SubjectSpec,
  UpdateStatusDto,
  UploadRecord,
  UpsertCustomStatRequest,
  UpsertResearchPresetRequest,
  VychitkaPreviewResponse,
  VychitkaSelectionRequest,
} from './types';

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
  }
}

export function formatSaveResearchError(
  err: unknown,
  tr: (ru: string, en: string) => string
): string {
  if (err instanceof ApiError && err.status === 409) {
    return tr(
      'Активная база изменилась после расчёта — отчёт не сохранён в чужую базу. Верните исходную базу или пересчитайте.',
      'Active database changed since calculation — refused to save into the wrong database. Switch back or recompute.'
    );
  }
  return err instanceof Error ? err.message : tr('Ошибка сохранения отчёта', 'Failed to save report');
}

const CLIENT_WINDOW_ID: string = (() => {
  try {
    if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
      return crypto.randomUUID();
    }
  } catch {
    // fallback below
  }
  return `win-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
})();

function getApiAuthHeaders(): Record<string, string> {
  const tok =
    typeof window !== 'undefined'
      ? (window as unknown as { __H2N5_API_TOKEN__?: unknown }).__H2N5_API_TOKEN__
      : undefined;
  return {
    'X-H2N5-Client-Id': CLIENT_WINDOW_ID,
    ...(typeof tok === 'string' && tok.length > 0 ? { 'X-H2N5-Token': tok } : {}),
  };
}

async function requestJson<T>(
  path: string,
  init?: RequestInit & { signal?: AbortSignal }
): Promise<T> {
  const res = await fetch(path, {
    ...init,
    headers: {
      ...getApiAuthHeaders(),
      ...(init?.body ? { 'Content-Type': 'application/json' } : {}),
      ...(init?.headers ?? {}),
    },
  });

  if (!res.ok) {
    let code = 'HTTP_ERROR';
    let message =
      getActiveUiLang() === 'en'
        ? `Server error (${res.status})`
        : `Ошибка сервера (${res.status})`;
    try {
      const payload = (await res.json()) as {
        error?: { code?: string; message?: string };
      };
      if (payload?.error?.code) code = payload.error.code;
      if (payload?.error?.message) message = payload.error.message;
    } catch {
      const text = await res.text().catch(() => '');
      if (text) message = text.slice(0, 240);
    }
    throw new ApiError(res.status, code, message);
  }

  return (await res.json()) as T;
}

function buildQuery(params: Record<string, string | number | boolean | null | undefined>): string {
  const sp = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null && v !== '') {
      sp.set(k, String(v));
    }
  }
  const str = sp.toString();
  return str ? `?${str}` : '';
}

let popupsListInflight: Promise<{ popups: PopupSummaryDto[] }> | null = null;
let popupsListCache: { value: { popups: PopupSummaryDto[] }; ts: number } | null = null;
const POPUPS_LIST_CACHE_TTL_MS = 5000;

export function invalidatePopupsListCache(): void {
  popupsListCache = null;
}

async function withInvalidatePopups<T>(p: Promise<T>): Promise<T> {
  try {
    return await p;
  } finally {
    popupsListCache = null;
  }
}

function awaitWithAbort<T>(p: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return p;
  if (signal.aborted) {
    return Promise.reject(new DOMException('Aborted', 'AbortError'));
  }
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(new DOMException('Aborted', 'AbortError'));
    signal.addEventListener('abort', onAbort, { once: true });
    p.then(
      (v) => {
        signal.removeEventListener('abort', onAbort);
        resolve(v);
      },
      (e) => {
        signal.removeEventListener('abort', onAbort);
        reject(e);
      }
    );
  });
}

export const api = {
  /* 1. Health & Databases */
  health: () => requestJson<HealthResponse>('/api/health'),

  listDatabases: () => requestJson<DatabasesResponse>('/api/databases'),

  openOrCreateDatabase: (path: string, createIfMissing = true, activate = true) =>
    requestJson<DatabaseInfo>('/api/databases', {
      method: 'POST',
      body: JSON.stringify({ path, create_if_missing: createIfMissing, activate }),
    }),

  activateDatabase: (path: string) =>
    requestJson<DatabaseInfo>('/api/databases/active', {
      method: 'POST',
      body: JSON.stringify({ path }),
    }),

  deleteDatabase: (path: string) =>
    requestJson<{ ok: boolean; deleted: string; freed_bytes: number }>('/api/databases/delete', {
      method: 'POST',
      body: JSON.stringify({ path }),
    }),

  backfillTournaments: () =>
    requestJson<BackfillTournamentsResponse>('/api/databases/backfill-tournaments', {
      method: 'POST',
    }),

  backfillFormatsBuyins: () =>
    requestJson<BackfillFormatsBuyinsResponse>('/api/databases/backfill-formats-buyins', {
      method: 'POST',
    }),

  rebuildDatabaseSummary: () =>
    requestJson<{ ok: boolean; players_updated: number }>('/api/databases/rebuild-summary', {
      method: 'POST',
    }),

  getSettings: () => requestJson<GlobalSettingsDto>('/api/settings'),

  saveSettings: (payload: {
    h2n_config_dir?: string | null;
    antifraud_profiles_dir?: string | null;
    sizing_buckets?: SizingBucketsConfig | null;
    ui_language?: 'ru' | 'en';
    ui_theme?: 'dark' | 'light' | 'neon' | 'aqua';
    last_subject_by_db?: Record<string, unknown>;
    set_last_subject?: { db_path: string; subject: unknown };
    patch_ui_prefs?: Record<string, unknown>;
    import_rename_hero_enabled?: boolean;
    import_rename_hero_nick?: string;
    hero_nick_presets?: string[];
  }) =>
    requestJson<GlobalSettingsDto>('/api/settings', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  /* Native OS Explorer Dialogs */
  pickFolder: (opts?: { title?: string; initial_dir?: string }) =>
    requestJson<{ cancelled: boolean; path: string | null }>('/api/dialogs/pick-folder', {
      method: 'POST',
      body: JSON.stringify(opts ?? {}),
    }),

  pickFiles: (opts?: {
    title?: string;
    initial_dir?: string;
    multiple?: boolean;
    filters?: Array<{ name: string; extensions: string[] }>;
  }) =>
    requestJson<{ cancelled: boolean; paths: string[] }>('/api/dialogs/pick-files', {
      method: 'POST',
      body: JSON.stringify(opts ?? {}),
    }),

  saveFile: (opts?: {
    title?: string;
    initial_dir?: string;
    default_name?: string;
    filters?: Array<{ name: string; extensions: string[] }>;
  }) =>
    requestJson<{ cancelled: boolean; path: string | null }>('/api/dialogs/save-file', {
      method: 'POST',
      body: JSON.stringify(opts ?? {}),
    }),

  revealPath: (path: string) =>
    requestJson<{ ok: boolean }>('/api/dialogs/reveal-path', {
      method: 'POST',
      body: JSON.stringify({ path }),
    }),

  /* Portable Config Export / Import (`.pdpack.json`) */
  exportConfigPack: (payload: {
    popup_ids?: number[] | null;
    include_all_popups?: boolean;
    include_custom_stats?: boolean;
    auto_include_popup_custom_stats?: boolean;
    include_sizing_buckets?: boolean;
    include_research_presets?: boolean;
    preset_ids?: number[] | null;
    include_aliases?: boolean;
    alias_ids?: number[] | null;
    pack_name?: string | null;
    output_path?: string | null;
  }) =>
    requestJson<ExportConfigResponse>('/api/config/export', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  importConfigPack: (payload: {
    file_path?: string | null;
    pack?: Record<string, unknown> | null;
    import_popups?: boolean;
    import_custom_stats?: boolean;
    import_sizing_buckets?: boolean;
    import_research_presets?: boolean;
    import_aliases?: boolean;
    popup_conflict_policy?: PopupConflictPolicy;
    dry_run?: boolean;
  }) =>
    requestJson<ImportConfigResponse>('/api/config/import', {
      method: 'POST',
      body: JSON.stringify(payload),
    })
      .then((res) => {
        invalidatePopupsListCache();
        return res;
      }),

  createStarterPopup: () =>
    withInvalidatePopups(
      requestJson<PopupSummaryDto>('/api/popups/starter', {
        method: 'POST',
      })
    ),

  createStarterSpinPopup: () =>
    withInvalidatePopups(
      requestJson<PopupSummaryDto>('/api/popups/starter-spin', {
        method: 'POST',
      })
    ),

  /* 2. Import, Uploads, Rollback, Compaction & Quarantine */
  importHands: (path: string, storeRawText = true, paths?: string[], renameHeroTo?: string | null) =>
    requestJson<ImportReceipt>('/api/import', {
      method: 'POST',
      body: JSON.stringify({
        path,
        paths: paths ?? [],
        store_raw_text: storeRawText,
        rename_hero_to: renameHeroTo || undefined,
      }),
    }),

  startImportJob: (path: string, storeRawText = true, paths?: string[], renameHeroTo?: string | null) =>
    requestJson<ImportJobStartResponse>('/api/import/start', {
      method: 'POST',
      body: JSON.stringify({
        path,
        paths: paths ?? [],
        store_raw_text: storeRawText,
        rename_hero_to: renameHeroTo || undefined,
      }),
    }),

  listImportJobs: () => requestJson<{ jobs: ImportJobStatus[] }>('/api/import/jobs'),

  getImportJob: (jobId: string, signal?: AbortSignal) =>
    requestJson<ImportJobStatus>(`/api/import/jobs/${encodeURIComponent(jobId)}`, { signal }),

  cancelImportJob: (jobId: string) =>
    requestJson<{ job_id: string; cancelling?: boolean; status?: string }>(
      `/api/import/jobs/${encodeURIComponent(jobId)}/cancel`,
      { method: 'POST' }
    ),

  /* 2b. Background Auto-Import Watch Folders */
  getAutoImportStatus: () =>
    requestJson<AutoImportStatusResponse>('/api/auto-import/status'),

  updateAutoImportConfig: (payload: {
    enabled?: boolean;
    poll_interval_secs?: number;
    folders?: AutoImportFolderConfig[];
  }) =>
    requestJson<AutoImportStatusResponse>('/api/auto-import/config', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  upsertWatchFolder: (payload: {
    id?: string;
    path: string;
    label?: string;
    enabled?: boolean;
    target_db_path?: string | null;
    store_raw_text?: boolean;
    rename_hero_to?: string | null;
    auto_enable_master?: boolean;
  }) =>
    requestJson<AutoImportStatusResponse>('/api/auto-import/folders', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  deleteWatchFolder: (folderId: string) =>
    requestJson<AutoImportStatusResponse>(`/api/auto-import/folders/${encodeURIComponent(folderId)}`, {
      method: 'DELETE',
    }),

  scanAutoImportNow: (forceImmediate = true) =>
    requestJson<AutoImportScanNowResponse>('/api/auto-import/scan-now', {
      method: 'POST',
      body: JSON.stringify({ force_immediate: forceImmediate }),
    }),

  discoverRoomFolders: () =>
    requestJson<{ detected: DetectedRoomFolderDto[] }>('/api/auto-import/discover'),

  listUploads: () =>
    requestJson<{ db_uuid: string; manifest_generation: number; uploads: UploadRecord[] }>(
      '/api/uploads'
    ),

  rollbackUpload: (
    uploadId: number,
    payload: { expected_db_uuid: string; expected_generation?: number | null }
  ) =>
    requestJson<{ upload_id: number; rolled_back: boolean }>(`/api/uploads/${uploadId}/rollback`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  compactDatabase: () =>
    requestJson<CompactReport>('/api/compact', {
      method: 'POST',
    }),

  startCompactJob: () =>
    requestJson<CompactJobStartResponse>('/api/compact/start', {
      method: 'POST',
    }),

  listCompactJobs: () => requestJson<{ jobs: CompactJobStatus[] }>('/api/compact/jobs'),

  getCompactJob: (jobId: string, signal?: AbortSignal) =>
    requestJson<CompactJobStatus>(`/api/compact/jobs/${encodeURIComponent(jobId)}`, { signal }),

  cancelCompactJob: (jobId: string) =>
    requestJson<{ job_id: string; cancelling?: boolean }>(
      `/api/compact/jobs/${encodeURIComponent(jobId)}/cancel`,
      { method: 'POST' }
    ),

  listQuarantine: (opts?: { upload_id?: number; limit?: number; offset?: number }) =>
    requestJson<QuarantineResponse>(`/api/quarantine${buildQuery(opts ?? {})}`),

  /* 3. Players, Aliases & Cohorts */
  listPlayers: (
    opts?: {
      player_id?: number;
      q?: string;
      room?: string;
      limit?: number;
      offset?: number;
      sort?: 'hands' | 'name' | 'net_bb' | 'ev_bb';
    },
    signal?: AbortSignal
  ) => requestJson<PlayersResponse>(`/api/players${buildQuery(opts ?? {})}`, { signal }),

  getPlayerGraph: (
    payload: { subject: SubjectSpec; filter?: FilterSpec | null; max_points?: number },
    signal?: AbortSignal
  ) =>
    requestJson<PlayerGraphResponse>('/api/players/graph', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  getSpinReport: (payload: SpinReportRequest, signal?: AbortSignal) =>
    requestJson<SpinAnalyticsReport>('/api/research/spin-report', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  listAliases: () => requestJson<{ aliases: AliasDto[]; folders?: string[] }>('/api/aliases'),

  saveAlias: (payload: { alias_id?: number; name: string; folder?: string; members: AliasMemberDto[] }) =>
    requestJson<AliasDto>('/api/aliases', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  deleteAlias: (aliasId: number) =>
    requestJson<{ deleted: boolean; alias_id: number }>(`/api/aliases/${aliasId}`, {
      method: 'DELETE',
    }),

  batchDeleteAliases: (aliasIds: number[]) =>
    requestJson<BatchDeleteAliasesResponse>('/api/aliases/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ alias_ids: aliasIds }),
    }),

  batchMoveAliasesFolder: (aliasIds: number[], folder: string) =>
    requestJson<{ updated_count: number; folder: string; folders: string[] }>('/api/aliases/batch-folder', {
      method: 'POST',
      body: JSON.stringify({ alias_ids: aliasIds, folder }),
    }),

  scanH2nAliases: (configPath?: string) =>
    requestJson<ScanH2nAliasesResponse>('/api/aliases/scan-h2n', {
      method: 'POST',
      body: JSON.stringify({ config_path: configPath?.trim() || null }),
    }),

  importH2nAliases: (configPath: string, aliasNames: string[] = []) =>
    requestJson<AliasImportH2nResponse>('/api/aliases/import-h2n', {
      method: 'POST',
      body: JSON.stringify({ config_path: configPath, alias_names: aliasNames }),
    }),

  listCohorts: (includeMembers = false) =>
    requestJson<{ cohorts: CohortDto[]; folders?: string[] }>(
      `/api/cohorts${includeMembers ? '?include_members=true' : ''}`
    ),

  createCohort: (payload: {
    name: string;
    mode: 'explicit' | 'dynamic';
    folder?: string;
    player_ids?: number[];
    rule?: CohortRule | null;
  }) =>
    requestJson<CohortDto>('/api/cohorts', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  deleteCohort: (cohortId: number) =>
    requestJson<{ deleted: boolean; cohort_id: number }>(`/api/cohorts/${cohortId}`, {
      method: 'DELETE',
    }),

  batchDeleteCohorts: (cohortIds: number[]) =>
    requestJson<{ deleted_count: number; requested_count: number }>('/api/cohorts/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ cohort_ids: cohortIds }),
    }),

  batchMoveCohortsFolder: (cohortIds: number[], folder: string) =>
    requestJson<{ updated_count: number; folder: string; folders: string[] }>('/api/cohorts/batch-folder', {
      method: 'POST',
      body: JSON.stringify({ cohort_ids: cohortIds, folder }),
    }),

  /* 4. H2N3 Config Scanner & Importer */
  scanH2nConfig: (path?: string) =>
    requestJson<H2nScanResponse>('/api/h2n/scan', {
      method: 'POST',
      body: JSON.stringify({ path: path || null }),
    }),

  importH2nPopups: (payload: {
    config_path?: string | null;
    names?: string[];
    include_huds?: boolean;
    popupstudio_project_path?: string | null;
    popup_conflict_policy?: PopupConflictPolicy;
  }) =>
    withInvalidatePopups(
      requestJson<H2nImportResponse>('/api/h2n/import', {
        method: 'POST',
        body: JSON.stringify(payload),
      })
    ),

  /* 5. Popups & Evaluation & XLSX Export */
  listPopups: (signal?: AbortSignal) => {
    if (popupsListCache && Date.now() - popupsListCache.ts < POPUPS_LIST_CACHE_TTL_MS) {
      return awaitWithAbort(Promise.resolve(popupsListCache.value), signal);
    }
    if (!popupsListInflight) {
      popupsListInflight = requestJson<{ popups: PopupSummaryDto[] }>('/api/popups')
        .then((res) => {
          popupsListCache = { value: res, ts: Date.now() };
          return res;
        })
        .finally(() => {
          popupsListInflight = null;
        });
    }
    return awaitWithAbort(popupsListInflight, signal);
  },

  getPopup: (popupId: number, signal?: AbortSignal) =>
    requestJson<PopupDetailDto>(`/api/popups/${popupId}`, { signal }),

  getPopupRaw: (popupId: number, slim = true, signal?: AbortSignal) =>
    requestJson<RawPopupResponse>(`/api/popups/${popupId}/raw${buildQuery({ slim })}`, {
      signal,
    }),

  createPopup: (payload: UpsertPopupRequest | RawPopupLayout) =>
    withInvalidatePopups(
      requestJson<UpsertPopupResponse>('/api/popups', {
        method: 'POST',
        body: JSON.stringify(payload),
      })
    ),

  updatePopup: (popupId: number, payload: UpsertPopupRequest | RawPopupLayout) =>
    withInvalidatePopups(
      requestJson<UpsertPopupResponse>(`/api/popups/${popupId}`, {
        method: 'PUT',
        body: JSON.stringify(payload),
      })
    ),

  duplicatePopup: (popupId: number, name?: string) =>
    withInvalidatePopups(
      requestJson<PopupSummaryDto>(`/api/popups/${popupId}/duplicate`, {
        method: 'POST',
        body: JSON.stringify(name ? { name } : {}),
      })
    ),

  listPopupStats: (
    popupId: number,
    opts?: { q?: string; page_id?: string; limit?: number; offset?: number },
    signal?: AbortSignal
  ) =>
    requestJson<PopupStatsSearchResponse>(
      `/api/popups/${popupId}/stats${buildQuery(opts ?? {})}`,
      { signal }
    ),

  searchAllPopupStats: (
    opts?: { q?: string; exclude_popup_id?: number; limit?: number; offset?: number },
    signal?: AbortSignal
  ) =>
    requestJson<GlobalPopupStatsSearchResponse>(
      `/api/popups/stats/search${buildQuery(opts ?? {})}`,
      { signal }
    ),

  deletePopup: (popupId: number) =>
    withInvalidatePopups(
      requestJson<{ deleted: boolean; popup_id: number }>(`/api/popups/${popupId}`, {
        method: 'DELETE',
      })
    ),

  evaluatePopup: (
    popupId: number,
    payload: { subject: SubjectSpec; filter?: FilterSpec | null; page_ids?: string[] | null },
    signal?: AbortSignal
  ) =>
    requestJson<PopupEvaluateResponse>(`/api/popups/${popupId}/evaluate`, {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  exportPopupXlsx: async (
    popupId: number,
    popupName: string,
    payload: { subject: SubjectSpec; filter?: FilterSpec | null }
  ) => {
    const res = await fetch(`/api/popups/${popupId}/export-xlsx`, {
      method: 'POST',
      headers: {
        ...getApiAuthHeaders(),
        'Content-Type': 'application/json',
      },
      body: JSON.stringify(payload),
    });
    if (!res.ok) {
      throw new ApiError(
        res.status,
        'EXPORT_ERROR',
        getActiveUiLang() === 'en'
          ? `Failed to export .xlsx (${res.status})`
          : `Не удалось экспортировать .xlsx (${res.status})`
      );
    }
    const blob = await res.blob();
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    const safeName = popupName.replace(/[\\/:*?"<>|]+/g, '_');
    a.download = `${safeName}.xlsx`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  },

  /* 6. Stats Catalog, Custom Stats, Inspector & Preview */
  getStatsCatalog: () => requestJson<StatCatalogResponse>('/api/stats/catalog'),

  listCustomStats: () => requestJson<{ stats: CustomStatDto[] }>('/api/stats/custom'),

  saveCustomStat: (payload: UpsertCustomStatRequest) =>
    requestJson<CustomStatDto>('/api/stats/custom', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  deleteCustomStat: (statId: string) =>
    requestJson<{ deleted: boolean; stat_id: string }>(
      `/api/stats/custom/${encodeURIComponent(statId)}`,
      { method: 'DELETE' }
    ),

  addStatToPopup: (payload: AddStatToPopupRequest) =>
    withInvalidatePopups(
      requestJson<AddStatToPopupResponse>('/api/popups/add-stat', {
        method: 'POST',
        body: JSON.stringify(payload),
      })
    ),

  inspectStat: (payload: StatsInspectRequest, signal?: AbortSignal) =>
    requestJson<StatsInspectResponse>('/api/stats/inspect', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  previewStat: (payload: StatsPreviewRequest, signal?: AbortSignal) =>
    requestJson<StatsPreviewResponse>('/api/stats/preview', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  /* 7. Hand Viewer & Detached Floating Hand Windows */
  getHand: (handUid: number, targetPlayerId?: number | null, signal?: AbortSignal, aliasId?: number | null) =>
    requestJson<HandDetailResponse>(
      `/api/hands/${handUid}${buildQuery({ target_player_id: targetPlayerId, alias_id: aliasId })}`,
      { signal }
    ),

  copyImageToClipboard: (payload: {
    width: number;
    height: number;
    rgba_base64: string;
    png_base64?: string;
  }) =>
    requestJson<{ ok: boolean; unsupported: boolean }>('/api/clipboard/image', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  getHandSummaries: (
    handUids: number[],
    targetPlayerId?: number | null,
    signal?: AbortSignal,
    aliasId?: number | null
  ) =>
    requestJson<{ items: HandPreviewItemDto[] }>('/api/hands/summaries', {
      method: 'POST',
      body: JSON.stringify({
        hand_uids: handUids,
        target_player_id: targetPlayerId ?? null,
        alias_id: aliasId ?? null,
      },),
      signal,
    }),

  listStarredHandIds: (signal?: AbortSignal) =>
    requestJson<StarredHandIdsResponse>('/api/hands/starred/ids', { signal }),

  listStarredHands: (
    limit = 500,
    offset = 0,
    opts?: { folderId?: number | null; unfiled?: boolean },
    signal?: AbortSignal
  ) =>
    requestJson<StarredHandsListResponse>(
      `/api/hands/starred${buildQuery({
        limit,
        offset,
        folder_id: opts?.unfiled ? undefined : opts?.folderId,
        unfiled: opts?.unfiled ? true : undefined,
      })}`,
      { signal }
    ),

  upsertStarredHand: (
    handUid: number,
    payload: {
      target_player_id?: number | null;
      note?: string | null;
      folder_id?: number | null;
      expected_db_uuid?: string | null;
    }
  ) =>
    requestJson<StarredHandUpsertResponse>(`/api/hands/${handUid}/star`, {
      method: 'PUT',
      body: JSON.stringify(payload),
    }),

  listStarredFolders: (signal?: AbortSignal) =>
    requestJson<StarredFoldersListResponse>('/api/hands/starred/folders', { signal }),

  createStarredFolder: (name: string, color?: string, expectedDbUuid?: string | null) =>
    requestJson<StarredFolderMutationResponse>('/api/hands/starred/folders', {
      method: 'POST',
      body: JSON.stringify({
        name,
        color: color ?? '',
        ...(expectedDbUuid?.trim() ? { expected_db_uuid: expectedDbUuid.trim() } : {}),
      }),
    }),

  renameStarredFolder: (folderId: number, name: string, color?: string) =>
    requestJson<StarredFolderMutationResponse>(`/api/hands/starred/folders/${folderId}`, {
      method: 'PATCH',
      body: JSON.stringify(color === undefined ? { name } : { name, color }),
    }),

  deleteStarredFolder: (folderId: number) =>
    requestJson<DeleteStarredFolderResponse>(`/api/hands/starred/folders/${folderId}`, {
      method: 'DELETE',
    }),

  moveStarredHands: (handUids: number[], folderId: number | null) =>
    requestJson<MoveStarredHandsResponse>('/api/hands/starred/move', {
      method: 'POST',
      body: JSON.stringify({ hand_uids: handUids, folder_id: folderId }),
    }),

  deleteStarredHand: (handUid: number, expectedDbUuid?: string | null) =>
    requestJson<{ removed: boolean; total_starred: number }>(
      `/api/hands/${handUid}/star${buildQuery({
        expected_db_uuid: expectedDbUuid?.trim() || undefined,
      })}`,
      {
        method: 'DELETE',
      }
    ),

  clearStarredHands: () =>
    requestJson<{ removed: number; total_starred: number }>('/api/hands/starred', {
      method: 'DELETE',
    }),

  exportStarredHandsRaw: (handUids?: number[]) =>
    requestJson<StarredHandsRawResponse>('/api/hands/starred/raw', {
      method: 'POST',
      body: JSON.stringify(handUids ? { hand_uids: handUids } : {}),
    }),

  previewHandsExport: (payload: ExportHandsFilterRequest, signal?: AbortSignal) =>
    requestJson<ExportHandsPreviewResponse>('/api/hands/export/preview', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  startHandsExport: (payload: ExportHandsStartRequest) =>
    requestJson<ExportJobStatusDto>('/api/hands/export/start', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  getHandsExportJob: (jobId: string, signal?: AbortSignal) =>
    requestJson<ExportJobStatusDto>(`/api/hands/export/jobs/${encodeURIComponent(jobId)}`, {
      signal,
    }),

  cancelHandsExportJob: (jobId: string) =>
    requestJson<{ job_id: string; cancelling: boolean; status: ExportJobStatusDto }>(
      `/api/hands/export/jobs/${encodeURIComponent(jobId)}/cancel`,
      { method: 'POST', body: JSON.stringify({}) }
    ),

  downloadHandsExport: async (
    payload: ExportHandsFilterRequest,
    signal?: AbortSignal
  ): Promise<{ blob: Blob; filename: string }> => {
    const res = await fetch('/api/hands/export/download', {
      method: 'POST',
      signal,
      headers: {
        ...getApiAuthHeaders(),
        'Content-Type': 'application/json',
      },
      body: JSON.stringify(payload),
    });
    if (!res.ok) {
      let code = 'HTTP_ERROR';
      let message =
        getActiveUiLang() === 'en'
          ? `Server error (${res.status})`
          : `Ошибка сервера (${res.status})`;
      try {
        const errBody = (await res.json()) as { error?: { code?: string; message?: string } };
        if (errBody?.error?.code) code = errBody.error.code;
        if (errBody?.error?.message) message = errBody.error.message;
      } catch {
        const text = await res.text().catch(() => '');
        if (text) message = text.slice(0, 240);
      }
      throw new ApiError(res.status, code, message);
    }
    const cd = res.headers.get('Content-Disposition') || '';
    const m = /filename="?([^";\r\n]+)"?/i.exec(cd);
    const filename =
      m?.[1] || (payload.output_mode && payload.output_mode !== 'single_txt' ? 'bulochka_hands.zip' : 'bulochka_hands.txt');
    const blob = await res.blob();
    return { blob, filename };
  },

  openHandWindow: (payload: {
    hand_uid: number;
    target_player_id?: number | null;
    alias_id?: number | null;
    hand_list?: number[];
    hand_targets?: (number | null)[];
    hand_aliases?: (number | null)[];
    mode?: 'plain' | 'table' | 'both';
    unit?: 'bb' | 'cash';
    mask?: boolean;
    db_path?: string | null;
    title?: string;
  }) =>
    requestJson<{
      ok: boolean;
      native: boolean;
      window_id: number | null;
      query: string;
      width: number;
      height: number;
    }>('/api/windows/hand', {
      method: 'POST',
      body: JSON.stringify({
        hand_uid: payload.hand_uid,
        target_player_id: payload.target_player_id ?? null,
        alias_id: payload.alias_id ?? null,
        hand_list: payload.hand_list ?? [],
        hand_targets: payload.hand_targets ?? [],
        hand_aliases: payload.hand_aliases ?? [],
        mode: payload.mode ?? 'plain',
        unit: payload.unit ?? 'bb',
        mask: Boolean(payload.mask),
        db_path: payload.db_path ?? null,
        title: payload.title,
      }),
    }),

  openPopupWindow: (payload: {
    popup_id: number;
    page_id?: string | null;
    subject_kind?: string | null;
    player_id?: number | null;
    alias_id?: number | null;
    cohort_id?: number | null;
    subject_label?: string | null;
    filter_json?: string | null;
    db_path?: string | null;
    zoom?: number | null;
    zoom_mode?: 'fit' | 'fit-width' | null;
    title?: string | null;
  }) =>
    requestJson<{
      ok: boolean;
      native: boolean;
      window_id: number | null;
      query: string;
      width: number;
      height: number;
    }>('/api/windows/popup', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  openBulochkaAskWindow: (payload: {
    src?: 'local' | 'cabinet' | 'study';
    hand_uid?: number | null;
    target_player_id?: number | null;
    alias_id?: number | null;
    cabinet_hand_id?: string | null;
    study_eval_key?: string | null;
    focus_dec_index?: number | null;
    db_path?: string | null;
    db_uuid?: string | null;
    title?: string | null;
  }) =>
    requestJson<{
      ok: boolean;
      native: boolean;
      window_id: number | null;
      query: string;
      width: number;
      height: number;
    }>('/api/windows/bulochka-ask', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  getWindowZoom: () =>
    requestJson<{ ok: boolean; native: boolean; zoom: number }>('/api/windows/zoom'),

  setWindowZoom: (zoom: number) =>
    requestJson<{ ok: boolean; native: boolean; zoom: number }>('/api/windows/zoom', {
      method: 'POST',
      body: JSON.stringify({ zoom }),
    }),

  pinDetachedWindow: (windowId: number, alwaysOnTop: boolean) =>
    requestJson<{ ok: boolean }>(`/api/windows/${windowId}/pin`, {
      method: 'POST',
      body: JSON.stringify({ always_on_top: alwaysOnTop }),
    }),

  resizeDetachedWindow: (
    windowId: number,
    width: number,
    height: number,
    opts?: { mode?: 'plain' | 'table' | 'both' | 'popup' | string; auto_fit?: boolean }
  ) =>
    requestJson<{ ok: boolean }>(`/api/windows/${windowId}/resize`, {
      method: 'POST',
      body: JSON.stringify({
        width,
        height,
        mode: opts?.mode ?? null,
        auto_fit: Boolean(opts?.auto_fit),
      }),
    }),

  /* 8. Research & Scripts */
  listResearch: (opts?: { kind?: string; limit?: number; offset?: number }) =>
    requestJson<{
      runs: ResearchRunSummary[];
      folders: string[];
      current_db_uuid?: string;
      current_db_snapshot_sig?: string;
    }>(
      `/api/research${buildQuery(opts ?? {})}`
    ),

  saveResearchRun: (payload: SaveResearchRunRequest) =>
    requestJson<ResearchRunSummary>('/api/research/runs', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  compareResearch: (payload: ResearchCompareRequest, signal?: AbortSignal) =>
    requestJson<ResearchCompareResponse>('/api/research/compare', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  computePotsReport: (payload: PotsReportRequest, signal?: AbortSignal) =>
    requestJson<PotsReportResponse>('/api/research/pots-report', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  queryPotsReportHands: (
    payload: PotsReportRequest & {
      drill?: PotBucketDrill | null;
      sort?: PotHandsSort;
      offset?: number;
      limit?: number;
    },
    signal?: AbortSignal
  ) =>
    requestJson<PotHandsPageResult>('/api/research/pots-report/hands', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  queryPotsReportHandUids: (
    payload: PotsReportRequest & {
      drill?: PotBucketDrill | null;
      sort?: PotHandsSort;
      limit?: number;
      only_with_hole_cards?: boolean;
    },
    signal?: AbortSignal
  ) =>
    requestJson<PotsReportHandUidsResponse>('/api/research/pots-report/hand-uids', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  queryPotsReportTournamentHands: (
    payload: {
      subject?: SubjectSpec;
      player_id?: number | null;
      room_id: number;
      tournament_hash: string;
      limit?: number;
      tail?: boolean;
    },
    signal?: AbortSignal
  ) =>
    requestJson<{ eval_ms: number; total: number; hands: PotTopHand[] }>(
      '/api/research/pots-report/tournament-hands',
      {
        method: 'POST',
        body: JSON.stringify(payload),
        signal,
      }
    ),

  getResearchRun: (runId: number, expectedDbUuid?: string | null) =>
    requestJson<ResearchRunDetail>(
      `/api/research/${runId}${buildQuery({ expected_db_uuid: expectedDbUuid || undefined })}`
    ),

  exportResearchRun: (runId: number, expectedDbUuid?: string | null) =>
    requestJson<PortableResearchReport>(
      `/api/research/${runId}/export${buildQuery({ expected_db_uuid: expectedDbUuid || undefined })}`
    ),

  importResearchRun: (payload: {
    report?: PortableResearchReport;
    json_text?: string;
    folder?: string;
    title?: string;
  }) =>
    requestJson<ResearchRunDetail>('/api/research/import', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  deleteResearchRun: (runId: number, expectedDbUuid?: string) => {
    const exp = expectedDbUuid?.trim();
    const qs = exp ? buildQuery({ expected_db_uuid: exp }) : '';
    return requestJson<{ deleted: boolean; run_id: number }>(`/api/research/${runId}${qs}`, {
      method: 'DELETE',
      headers: exp ? { 'X-Expected-Db-Uuid': exp } : undefined,
    });
  },

  moveResearchRunFolder: (runId: number, folder: string, expectedDbUuid?: string) =>
    requestJson<{ updated: boolean; id: number; folder: string }>(
      `/api/research/${runId}/folder`,
      {
        method: 'PATCH',
        body: JSON.stringify({
          folder,
          ...(expectedDbUuid?.trim() ? { expected_db_uuid: expectedDbUuid.trim() } : {}),
        }),
      }
    ),

  runResearchScript: (
    payload: {
      script_path: string;
      args?: string[];
      timeout_secs?: number;
      folder?: string;
      save_preset_name?: string | null;
      save_preset_description?: string | null;
      save_preset_folder?: string | null;
    },
    signal?: AbortSignal
  ) =>
    requestJson<ScriptRunResponse>('/api/research/run-script', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  listResearchPresets: (kind?: 'script' | 'compare_matrix' | 'pots_report' | 'pots_spot') =>
    requestJson<{ presets: ResearchPresetDto[]; folders: string[] }>(
      `/api/research/presets${buildQuery({ kind })}`
    ),

  saveResearchPreset: (payload: UpsertResearchPresetRequest) =>
    requestJson<ResearchPresetDto>('/api/research/presets', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  deleteResearchPreset: (presetId: number) =>
    requestJson<{ deleted: boolean; preset_id: number }>(
      `/api/research/presets/${presetId}`,
      { method: 'DELETE' }
    ),

  moveResearchPresetFolder: (presetId: number, folder: string) =>
    requestJson<{ updated: boolean; id: number; folder: string }>(
      `/api/research/presets/${presetId}/folder`,
      {
        method: 'PATCH',
        body: JSON.stringify({ folder }),
      }
    ),

  getResearchPresetCode: (presetId: number) =>
    requestJson<ResearchPresetCodeResponse>(`/api/research/presets/${presetId}/code`),

  runResearchPreset: (
    presetId: number,
    opts?: {
      args?: string[];
      timeout_secs?: number;
      folder?: string;
      approve_script_sha256?: string;
    },
    signal?: AbortSignal
  ) =>
    requestJson<ScriptRunResponse>(`/api/research/presets/${presetId}/run`, {
      method: 'POST',
      body: JSON.stringify(opts ?? {}),
      signal,
    }),

  listResearchFolders: (scope: ResearchFolderScope) =>
    requestJson<ResearchFoldersResponse>(`/api/research/folders${buildQuery({ scope })}`),

  createResearchFolder: (
    scope: ResearchFolderScope,
    folder: string,
    expectedDbUuid?: string
  ) =>
    requestJson<ResearchFoldersResponse>('/api/research/folders', {
      method: 'POST',
      body: JSON.stringify({
        scope,
        folder,
        ...(expectedDbUuid?.trim() ? { expected_db_uuid: expectedDbUuid.trim() } : {}),
      }),
    }),

  renameResearchFolder: (
    scope: ResearchFolderScope,
    old_folder: string,
    new_folder: string,
    expectedDbUuid?: string
  ) =>
    requestJson<ResearchFoldersResponse>('/api/research/folders', {
      method: 'PUT',
      body: JSON.stringify({
        scope,
        old_folder,
        new_folder,
        ...(expectedDbUuid?.trim() ? { expected_db_uuid: expectedDbUuid.trim() } : {}),
      }),
    }),

  deleteResearchFolder: (scope: ResearchFolderScope, folder: string, expectedDbUuid?: string) =>
    requestJson<ResearchFoldersResponse>('/api/research/folders', {
      method: 'DELETE',
      body: JSON.stringify({
        scope,
        folder,
        ...(expectedDbUuid?.trim() ? { expected_db_uuid: expectedDbUuid.trim() } : {}),
      }),
    }),

  /* 9. AntiFraud & Marks */
  listAntifraudProfiles: (signal?: AbortSignal) =>
    requestJson<{ profiles: AntiFraudProfileSummary[] }>('/api/antifraud/profiles', { signal }),

  runAntifraud: (
    payload: {
      profile_id?: string | null;
      profile_path?: string | null;
      min_hands?: number;
      filter?: FilterSpec | null;
      custom_profile_json?: Record<string, unknown> | null;
      save?: boolean;
      title?: string;
      folder?: string;
    },
    signal?: AbortSignal
  ) =>
    requestJson<AntiFraudRunResponse>('/api/antifraud/run', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  getAntifraudPortrait: (playerId: number, filter?: FilterSpec | null, signal?: AbortSignal) =>
    requestJson<AntiFraudPortraitResponse>(`/api/antifraud/portrait/${playerId}`, {
      method: 'POST',
      body: JSON.stringify({ filter: filter ?? {} }),
      signal,
    }),

  runSimilarity: (
    payload: {
      player_ids?: number[];
      min_hands?: number;
      top_pairs?: number;
      include_detectors?: boolean;
      filter?: FilterSpec | null;
      save?: boolean;
      title?: string;
      folder?: string;
      scan_limit?: number;
      focus_player_id?: number | null;
    },
    signal?: AbortSignal
  ) =>
    requestJson<AntiFraudSimilarityResponse>('/api/antifraud/similarity', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  listMarks: (room?: string) =>
    requestJson<{ marks: PlayerMarkDto[] }>(`/api/marks${buildQuery({ room })}`),

  saveMark: (payload: { room: string; player_name: string; mark: PlayerMarkKind; note: string }) =>
    requestJson<PlayerMarkDto | { deleted: boolean }>('/api/marks', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  /* 10. Native Bulochka.gg Integration */
  bulochkaStatus: (refresh = false, signal?: AbortSignal) =>
    requestJson<BulochkaStatusDto>(
      `/api/bulochka/status?refresh=${refresh ? 'true' : 'false'}`,
      { signal }
    ),

  bulochkaConnect: (payload: { api_key: string; base_url?: string | null }) =>
    requestJson<BulochkaStatusDto>('/api/bulochka/connect', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  bulochkaStartBrowserConnect: () =>
    requestJson<StartBrowserAuthResponse>(
      '/api/bulochka/connect/start-browser',
      { method: 'POST', body: JSON.stringify({}) }
    ),

  bulochkaPreferences: (payload: {
    ask_model?: string;
    ask_effort?: string;
    show_promo_without_key?: boolean;
    base_url?: string;
  }) =>
    requestJson<BulochkaStatusDto>('/api/bulochka/preferences', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  bulochkaDisconnect: () =>
    requestJson<BulochkaStatusDto>('/api/bulochka/disconnect', {
      method: 'POST',
      body: JSON.stringify({}),
    }),

  bulochkaHandState: (
    handUid: number,
    targetPlayerId?: number | null,
    signal?: AbortSignal,
    aliasId?: number | null,
    expectedDbUuid?: string | null
  ) =>
    requestJson<BulochkaHandStateResponse>(
      `/api/bulochka/hands/${handUid}${buildQuery({
        target_player_id: targetPlayerId,
        alias_id: aliasId,
        expected_db_uuid: expectedDbUuid,
      })}`,
      { signal }
    ),

  bulochkaEvaluateHand: (
    handUid: number,
    payload?: { target_player_id?: number | null; alias_id?: number | null; force?: boolean }
  ) =>
    requestJson<BulochkaEvaluateHandResponse>(`/api/bulochka/hands/${handUid}/evaluate`, {
      method: 'POST',
      body: JSON.stringify(payload ?? {}),
    }),

  bulochkaAskHand: (
    handUid: number,
    payload: {
      target_player_id?: number | null;
      alias_id?: number | null;
      expected_db_uuid?: string | null;
      question?: string | null;
      model?: string | null;
      effort?: string | null;
      lang?: 'ru' | 'en';
      thread_id?: string | null;
      focus_dec_index?: number | null;
    }
  ) =>
    requestJson<BulochkaHandAskRecord>(`/api/bulochka/hands/${handUid}/ask`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  bulochkaGetAsk: (askId: string, signal?: AbortSignal) =>
    requestJson<BulochkaHandAskRecord>(`/api/bulochka/ask/${encodeURIComponent(askId)}`, {
      signal,
    }),

  bulochkaCabinetHand: (remoteHandId: string, signal?: AbortSignal) =>
    requestJson<HandDetailResponse>(
      `/api/bulochka/cabinet/hands/${encodeURIComponent(remoteHandId)}`,
      { signal }
    ),

  bulochkaCabinetHandState: (remoteHandId: string, signal?: AbortSignal) =>
    requestJson<BulochkaHandStateResponse>(
      `/api/bulochka/cabinet/hands/${encodeURIComponent(remoteHandId)}/state`,
      { signal }
    ),

  bulochkaCabinetHandAsk: (
    remoteHandId: string,
    payload: {
      question?: string | null;
      model?: string | null;
      effort?: string | null;
      lang?: 'ru' | 'en';
      thread_id?: string | null;
      focus_dec_index?: number | null;
      player?: string | null;
    }
  ) =>
    requestJson<BulochkaHandAskRecord>(
      `/api/bulochka/cabinet/hands/${encodeURIComponent(remoteHandId)}/ask`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      }
    ),

  bulochkaStudyHand: (evalKey: string, signal?: AbortSignal) =>
    requestJson<HandDetailResponse>(
      `/api/bulochka/study-hands/${encodeURIComponent(evalKey)}`,
      { signal }
    ),

  bulochkaStudyHandState: (evalKey: string, signal?: AbortSignal) =>
    requestJson<BulochkaHandStateResponse>(
      `/api/bulochka/study-hands/${encodeURIComponent(evalKey)}/state`,
      { signal }
    ),

  bulochkaStudyHandAsk: (
    evalKey: string,
    payload: {
      question?: string | null;
      model?: string | null;
      effort?: string | null;
      lang?: 'ru' | 'en';
      thread_id?: string | null;
      focus_dec_index?: number | null;
      player?: string | null;
    }
  ) =>
    requestJson<BulochkaHandAskRecord>(
      `/api/bulochka/study-hands/${encodeURIComponent(evalKey)}/ask`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      }
    ),

  bulochkaVychitkaPreview: (payload: VychitkaSelectionRequest, signal?: AbortSignal) =>
    requestJson<VychitkaPreviewResponse>('/api/bulochka/vychitka/preview', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  bulochkaVychitkaStart: (payload: VychitkaSelectionRequest) =>
    requestJson<StartVychitkaResponse>('/api/bulochka/vychitka/start', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  bulochkaVychitkaUploads: (signal?: AbortSignal) =>
    requestJson<{ uploads: BulochkaUploadRecord[] }>('/api/bulochka/vychitka/uploads', {
      signal,
    }),

  bulochkaVychitkaSync: (remoteId: string) =>
    requestJson<BulochkaUploadRecord>(
      `/api/bulochka/vychitka/sync/${encodeURIComponent(remoteId)}`,
      { method: 'POST', body: JSON.stringify({}) }
    ),

  bulochkaVychitkaCabinet: (signal?: AbortSignal) =>
    requestJson<{ cabinet: BulochkaCabinetState | null }>('/api/bulochka/vychitka/cabinet', {
      signal,
    }),

  bulochkaVychitkaSyncCabinet: (payload?: {
    force?: boolean;
    player?: string | null;
    import_missing_hands?: boolean | null;
  }) =>
    requestJson<SyncCabinetResponse>('/api/bulochka/vychitka/sync-cabinet', {
      method: 'POST',
      body: JSON.stringify(payload ?? {}),
    }),

  bulochkaVychitkaMistakes: (
    opts?: {
      scope?: 'cabinet' | 'db';
      hero_player_id?: number | null;
      hero_nick?: string | null;
      alias_id?: number | null;
      cohort_id?: number | null;
      player?: string | null;
      zone?: string;
      topic?: string;
      street?: string;
      only_unreviewed?: boolean;
      only_starred?: boolean;
      limit?: number;
      offset?: number;
    },
    signal?: AbortSignal
  ) =>
    requestJson<ListVychitkaMistakesResponse>(
      `/api/bulochka/vychitka/mistakes${buildQuery({
        scope: opts?.scope,
        hero_player_id: opts?.hero_player_id,
        hero_nick: opts?.hero_nick,
        alias_id: opts?.alias_id,
        cohort_id: opts?.cohort_id,
        player: opts?.player,
        zone: opts?.zone,
        topic: opts?.topic,
        street: opts?.street,
        only_unreviewed: opts?.only_unreviewed ? 'true' : undefined,
        only_starred: opts?.only_starred ? 'true' : undefined,
        limit: opts?.limit,
        offset: opts?.offset,
      })}`,
      { signal }
    ),

  bulochkaVychitkaMark: (payload: {
    hand_uid?: number;
    cabinet_hand_id?: string;
    study_eval_key?: string;
    hero_player_id?: number | null;
    reviewed?: boolean;
    starred?: boolean;
    player?: string | null;
  }) =>
    requestJson<{ updated: boolean }>('/api/bulochka/vychitka/mark', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  bulochkaBadges: (
    handUids: number[],
    heroPlayerId?: number | null,
    signal?: AbortSignal,
    aliasId?: number | null
  ) =>
    requestJson<{ badges: Record<string, BulochkaBadgeRecord> }>('/api/bulochka/badges', {
      method: 'POST',
      body: JSON.stringify({
        hand_uids: handUids,
        hero_player_id: heroPlayerId ?? null,
        alias_id: aliasId ?? null,
      }),
      signal,
    }),

  bulochkaStudyPreview: (payload: StudySetPreviewRequest, signal?: AbortSignal) =>
    requestJson<StudySetPreviewResponse>('/api/bulochka/study-sets/preview', {
      method: 'POST',
      body: JSON.stringify(payload),
      signal,
    }),

  bulochkaStudyStart: (payload: StartStudySetRequest) =>
    requestJson<StartStudySetResponse>('/api/bulochka/study-sets/start', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  bulochkaStudySets: (signal?: AbortSignal) =>
    requestJson<ListStudySetsResponse>('/api/bulochka/study-sets', { signal }),

  bulochkaStudySetDetail: (
    setId: string,
    opts?: { hero_player_id?: number | null; alias_id?: number | null; hero_nick?: string | null },
    signal?: AbortSignal
  ) =>
    requestJson<StudySetDetailResponse>(
      `/api/bulochka/study-sets/${encodeURIComponent(setId)}${buildQuery({
        hero_player_id: opts?.hero_player_id,
        alias_id: opts?.alias_id,
        hero_nick: opts?.hero_nick,
      })}`,
      { signal }
    ),

  bulochkaStudySetCancel: (setId: string) =>
    requestJson<{ cancelled: boolean; set: BulochkaStudySetRecord }>(
      `/api/bulochka/study-sets/${encodeURIComponent(setId)}/cancel`,
      { method: 'POST', body: JSON.stringify({}) }
    ),

  bulochkaStudySetDelete: (setId: string) =>
    requestJson<{ deleted: boolean }>(
      `/api/bulochka/study-sets/${encodeURIComponent(setId)}`,
      { method: 'DELETE' }
    ),

  bulochkaStudyFolders: () =>
    requestJson<StudyFoldersResponse>('/api/bulochka/study-folders'),

  bulochkaCreateStudyFolder: (folder: string) =>
    requestJson<StudyFoldersResponse>('/api/bulochka/study-folders', {
      method: 'POST',
      body: JSON.stringify({ folder }),
    }),

  bulochkaRenameStudyFolder: (oldFolder: string, newFolder: string) =>
    requestJson<StudyFoldersResponse>('/api/bulochka/study-folders', {
      method: 'PUT',
      body: JSON.stringify({ old_folder: oldFolder, new_folder: newFolder }),
    }),

  bulochkaDeleteStudyFolder: (folder: string) =>
    requestJson<StudyFoldersResponse>('/api/bulochka/study-folders', {
      method: 'DELETE',
      body: JSON.stringify({ folder }),
    }),

  bulochkaMoveStudySetFolder: (setId: string, folder: string) =>
    requestJson<{ updated: boolean; set_id: string; folder: string; folders: string[] }>(
      `/api/bulochka/study-sets/${encodeURIComponent(setId)}/folder`,
      { method: 'PATCH', body: JSON.stringify({ folder }) }
    ),

  bulochkaSyncStudySetsCloud: (force = false) =>
    requestJson<CloudStudySyncResponse>('/api/bulochka/study-sets/sync', {
      method: 'POST',
      body: JSON.stringify({ force }),
    }),

  /* Verified Signed Updates (Ed25519 + SHA-256) */
  getUpdateStatus: () => requestJson<UpdateStatusDto>('/api/updates/status'),

  checkForUpdates: () =>
    requestJson<UpdateStatusDto>('/api/updates/check', {
      method: 'POST',
      body: JSON.stringify({}),
    }),

  downloadUpdate: () =>
    requestJson<UpdateStatusDto>('/api/updates/download', {
      method: 'POST',
      body: JSON.stringify({}),
    }),

  launchUpdateInstaller: () =>
    requestJson<UpdateStatusDto>('/api/updates/launch-installer', {
      method: 'POST',
      body: JSON.stringify({}),
    }),

  openUpdatesFolder: () =>
    requestJson<{ opened: boolean; path: string }>('/api/updates/open-folder', {
      method: 'POST',
      body: JSON.stringify({}),
    }),

  setUpdatePreferences: (autoCheckUpdates: boolean) =>
    requestJson<UpdateStatusDto>('/api/updates/preferences', {
      method: 'POST',
      body: JSON.stringify({ auto_check_updates: autoCheckUpdates }),
    }),

  /* Free Community Popup Catalog (bulochka.gg) */
  listPopupCatalog: (
    params?: {
      q?: string;
      game_format?: string;
      table_size?: string;
      sort?: PopupCatalogSort;
      mine?: boolean;
      cursor?: string | null;
      limit?: number;
    },
    signal?: AbortSignal
  ) =>
    requestJson<PopupCatalogListResponse>(
      `/api/popups/catalog${buildQuery({
        q: params?.q?.trim() || undefined,
        game_format: params?.game_format && params.game_format !== 'all' ? params.game_format : undefined,
        table_size: params?.table_size && params.table_size !== 'all' ? params.table_size : undefined,
        sort: params?.sort || undefined,
        mine: params?.mine ? 1 : undefined,
        cursor: params?.cursor || undefined,
        limit: params?.limit,
      })}`,
      { signal }
    ),

  getCatalogPopup: (popupUid: string) =>
    requestJson<PopupCatalogItemResponse>(
      `/api/popups/catalog/${encodeURIComponent(popupUid)}`
    ),

  publishPopupToCatalog: (payload: PopupCatalogPublishRequest) =>
    requestJson<PopupCatalogItemResponse>('/api/popups/catalog', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  updateCatalogPopup: (popupUid: string, payload: PopupCatalogUpdateRequest) =>
    requestJson<PopupCatalogItemResponse>(
      `/api/popups/catalog/${encodeURIComponent(popupUid)}`,
      {
        method: 'PUT',
        body: JSON.stringify(payload),
      }
    ),

  deleteCatalogPopup: (popupUid: string) =>
    requestJson<PopupCatalogDeleteResponse>(
      `/api/popups/catalog/${encodeURIComponent(popupUid)}`,
      { method: 'DELETE' }
    ),

  likeCatalogPopup: (popupUid: string, liked: boolean) =>
    requestJson<PopupCatalogLikeResponse>(
      `/api/popups/catalog/${encodeURIComponent(popupUid)}/like`,
      {
        method: 'POST',
        body: JSON.stringify({ liked }),
      }
    ),

  installCatalogPopup: (popupUid: string) =>
    withInvalidatePopups(
      requestJson<PopupCatalogInstallResponse>(
        `/api/popups/catalog/${encodeURIComponent(popupUid)}/install`,
        { method: 'POST', body: JSON.stringify({}) }
      )
    ),
};
