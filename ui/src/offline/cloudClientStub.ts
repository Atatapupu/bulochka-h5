const OFFLINE_MSG = 'Cloud, update, and catalog features are disabled in Offline edition.';

function rejected(): Promise<never> {
  return Promise.reject(new Error(OFFLINE_MSG));
}

export function createCloudApi(
  _requestJson?: unknown,
  _buildQuery?: unknown,
  _withInvalidatePopups?: unknown
): Record<string, (...args: never[]) => Promise<never>> {
  return {
    openBulochkaAskWindow: rejected,
    bulochkaStatus: rejected,
    bulochkaConnect: rejected,
    bulochkaStartBrowserConnect: rejected,
    bulochkaPreferences: rejected,
    bulochkaDisconnect: rejected,
    bulochkaHandState: rejected,
    bulochkaEvaluateHand: rejected,
    bulochkaAskHand: rejected,
    bulochkaGetAsk: rejected,
    bulochkaCabinetHand: rejected,
    bulochkaCabinetHandState: rejected,
    bulochkaCabinetHandAsk: rejected,
    bulochkaStudyHand: rejected,
    bulochkaStudyHandState: rejected,
    bulochkaStudyHandAsk: rejected,
    bulochkaVychitkaPreview: rejected,
    bulochkaVychitkaStart: rejected,
    bulochkaVychitkaUploads: rejected,
    bulochkaVychitkaSync: rejected,
    bulochkaVychitkaCabinet: rejected,
    bulochkaVychitkaSyncCabinet: rejected,
    bulochkaVychitkaMistakes: rejected,
    bulochkaVychitkaMark: rejected,
    bulochkaBadges: rejected,
    bulochkaStudyPreview: rejected,
    bulochkaStudyStart: rejected,
    bulochkaStudySets: rejected,
    bulochkaStudySetDetail: rejected,
    bulochkaStudySetCancel: rejected,
    bulochkaStudySetDelete: rejected,
    bulochkaStudyFolders: rejected,
    bulochkaCreateStudyFolder: rejected,
    bulochkaRenameStudyFolder: rejected,
    bulochkaDeleteStudyFolder: rejected,
    bulochkaMoveStudySetFolder: rejected,
    bulochkaSyncStudySetsCloud: rejected,
    getUpdateStatus: rejected,
    checkForUpdates: rejected,
    downloadUpdate: rejected,
    launchUpdateInstaller: rejected,
    openUpdatesFolder: rejected,
    setUpdatePreferences: rejected,
    listPopupCatalog: rejected,
    getCatalogPopup: rejected,
    publishPopupToCatalog: rejected,
    updateCatalogPopup: rejected,
    deleteCatalogPopup: rejected,
    likeCatalogPopup: rejected,
    installCatalogPopup: rejected,
  };
}
