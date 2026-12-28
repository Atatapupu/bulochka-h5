export const IS_OFFLINE_BUILD: boolean = import.meta.env.VITE_OFFLINE_EDITION === '1';

let runtimeOffline: boolean = IS_OFFLINE_BUILD;

export function isOfflineEdition(): boolean {
  return IS_OFFLINE_BUILD || runtimeOffline;
}

export function setRuntimeOfflineEdition(offline: boolean): void {
  if (!IS_OFFLINE_BUILD) {
    runtimeOffline = Boolean(offline);
  }
}

export function getAppBrandName(): string {
  return isOfflineEdition() ? 'Bulochka-h5 Offline' : 'Bulochka-h5';
}

export const APP_BRAND_NAME = IS_OFFLINE_BUILD ? 'Bulochka-h5 Offline' : 'Bulochka-h5';
