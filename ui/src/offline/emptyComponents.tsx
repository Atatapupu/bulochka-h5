import type { ReactNode } from 'react';

function NullComponent(): ReactNode {
  return null;
}

export const BulochkaVychitkaPanel = NullComponent;
export const BulochkaHandPanel = NullComponent;
export const BulochkaBadgeGroup = NullComponent;
export const DetachedBulochkaAskWindow = NullComponent;
export const PopupCatalogModal = NullComponent;
export const SpotAnalysisModal = NullComponent;
export const SettingsCloudSections = NullComponent;

export function badgeFromHandState(): null {
  return null;
}

export function buildHeroDecisionStepMap(): number[] {
  return [];
}

export function findExactEvalSeat(): null {
  return null;
}

export function zoneCssClass(): string | null {
  return null;
}

export type PopupCatalogModalMode = 'browse' | 'publish';
