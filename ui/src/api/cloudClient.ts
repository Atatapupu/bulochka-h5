import type {
  BulochkaBadgeRecord,
  BulochkaCabinetState,
  BulochkaEvaluateHandResponse,
  BulochkaHandAskRecord,
  BulochkaHandStateResponse,
  BulochkaStatusDto,
  BulochkaStudySetRecord,
  BulochkaUploadRecord,
  CloudStudySyncResponse,
  HandDetailResponse,
  ListStudySetsResponse,
  ListVychitkaMistakesResponse,
  PopupCatalogDeleteResponse,
  PopupCatalogInstallResponse,
  PopupCatalogItemResponse,
  PopupCatalogLikeResponse,
  PopupCatalogListResponse,
  PopupCatalogPublishRequest,
  PopupCatalogSort,
  PopupCatalogUpdateRequest,
  StartBrowserAuthResponse,
  StartStudySetRequest,
  StartStudySetResponse,
  StartVychitkaResponse,
  StudyFoldersResponse,
  StudySetDetailResponse,
  StudySetPreviewRequest,
  StudySetPreviewResponse,
  SyncCabinetResponse,
  UpdateStatusDto,
  VychitkaPreviewResponse,
  VychitkaSelectionRequest,
} from './types';

type RequestJsonFn = <T>(
  path: string,
  init?: RequestInit & { signal?: AbortSignal }
) => Promise<T>;

type BuildQueryFn = (
  params: Record<string, string | number | boolean | null | undefined>
) => string;

type WithInvalidatePopupsFn = <T>(p: Promise<T>) => Promise<T>;

export function createCloudApi(
  requestJson: RequestJsonFn,
  buildQuery: BuildQueryFn,
  withInvalidatePopups: WithInvalidatePopupsFn
) {
  return {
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
          game_format:
            params?.game_format && params.game_format !== 'all' ? params.game_format : undefined,
          table_size:
            params?.table_size && params.table_size !== 'all' ? params.table_size : undefined,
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
}
