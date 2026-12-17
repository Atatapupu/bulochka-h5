import type { BulochkaAskModelDto } from '../../api/types';

/** Real underlying model names from bulochka.gg ENGINE_CONFIG (keeps retired keys only for rendering legacy threads). */
export const REAL_BULOCHKA_MODEL_NAMES: Record<string, string> = {
  gemini: 'Gemini 4 Argon',
  neon: 'Gemini 4 Neon',
  carbon: 'Gemini 4 Carbon',
  astra: 'GPT-6.3 Astra',
  sol: 'GPT-6.2 SOL',
  k3: 'Kimi K3.1 Pro',
  opus: 'Claude Opus 5.5',
  fable: 'Claude Fable 5.2',
  deepseek: 'DeepSeek Flash',
};

/** Retired Google models removed after price doubling / deprecation (fallback seamlessly to `neon`). */
export const RETIRED_BULOCHKA_MODELS = new Set<string>(['gemini', 'carbon']);

export function normalizeBulochkaAskModel(id?: string | null): string {
  const norm = (id ?? '').trim().toLowerCase();
  if (!norm || RETIRED_BULOCHKA_MODELS.has(norm)) {
    return 'neon';
  }
  return norm;
}

/** Full fallback catalog matching bulochka.gg 7 live models when /api/v1/me hasn't loaded yet. */
export const DEFAULT_BULOCHKA_MODELS: BulochkaAskModelDto[] = [
  { id: 'neon', label: 'Gemini 4 Neon', label_ru: 'Неоновая', label_en: 'Gemini 4 Neon', credits: 1, efforts: ['low', 'medium', 'high'] },
  { id: 'astra', label: 'GPT-6.3 Astra', label_ru: 'Космобулка', label_en: 'GPT-6.3 Astra', credits: 1, efforts: ['medium', 'high', 'xhigh'] },
  { id: 'sol', label: 'GPT-6.2 SOL', label_ru: 'Солнечная', label_en: 'GPT-6.2 SOL', credits: 1, efforts: ['medium', 'high', 'xhigh'] },
  { id: 'k3', label: 'Kimi K3.1 Pro', label_ru: 'Кимчи', label_en: 'Kimi K3.1 Pro', credits: 1, efforts: ['high'] },
  { id: 'opus', label: 'Claude Opus 5.5', label_ru: 'Венская', label_en: 'Claude Opus 5.5', credits: 2, efforts: ['medium', 'high', 'xhigh'] },
  { id: 'fable', label: 'Claude Fable 5.2', label_ru: 'Фаберже', label_en: 'Claude Fable 5.2', credits: 3, efforts: ['medium', 'high', 'xhigh'] },
  { id: 'deepseek', label: 'DeepSeek Flash', label_ru: 'Китайская', label_en: 'DeepSeek Flash', credits: 1, efforts: ['high', 'max'] },
];

const SHORT_SERVER_ALIASES = new Set<string>([
  'neon',
  'astra',
  'sol',
  'k3.1 pro',
  'opus 5.5',
  'fable 5.2',
  'deepseek v4.1 flash',
  'deepseek flash',
]);

/** Real model name without jokes/nicknames (used on EN buttons and ALWAYS on hover tooltips). */
export function getBulochkaRealModelName(
  m: Pick<BulochkaAskModelDto, 'id' | 'label' | 'model_label' | 'model'>
): string {
  const explicit = (m.model_label ?? m.model ?? '').trim();
  if (explicit) return explicit;
  const serverLabel = (m.label ?? '').trim();
  if (
    serverLabel &&
    !SHORT_SERVER_ALIASES.has(serverLabel.toLowerCase()) &&
    serverLabel.toLowerCase() !== m.id.toLowerCase()
  ) {
    return serverLabel;
  }
  return REAL_BULOCHKA_MODEL_NAMES[m.id] || serverLabel || m.id;
}

/** Button display label: playful Russian names on RU, clean real model names on EN. */
export function getBulochkaModelButtonLabel(
  m: Pick<BulochkaAskModelDto, 'id' | 'label' | 'label_ru'>,
  lang: 'ru' | 'en'
): string {
  if (lang === 'ru') {
    return m.label_ru || getBulochkaRealModelName(m);
  }
  return getBulochkaRealModelName(m);
}

/** Hover tooltip: always shows the actual underlying model name (never repeats the playful nickname). */
export function getBulochkaModelTooltip(
  m: Pick<BulochkaAskModelDto, 'id' | 'label' | 'credits'>,
  lang: 'ru' | 'en'
): string {
  const real = getBulochkaRealModelName(m);
  return `${real} · ${m.credits} ${lang === 'ru' ? 'кр.' : 'cr.'}`;
}

export type BulochkaTopupTab = 'sub' | 'hands' | 'credits';

export function getBulochkaTopupUrl(tab: BulochkaTopupTab = 'sub'): string {
  return `https://bulochka.gg/account/topup?tab=${tab}`;
}

export function openBulochkaTopup(tab: BulochkaTopupTab = 'sub'): void {
  window.open(getBulochkaTopupUrl(tab), '_blank', 'noopener');
}

export function recommendVychitkaTopupTab(
  acc?: { trial?: { active?: boolean } | null; hands_left?: number | null } | null
): BulochkaTopupTab {
  if (acc?.trial?.active || (acc?.hands_left ?? 0) < 2000) return 'sub';
  return 'hands';
}

export function sanitizeHandLimitInput(raw: string, max = 200_000): number | null {
  const digits = raw.replace(/\s+/g, '').trim();
  if (!digits) return null;
  const parsed = Number.parseInt(digits, 10);
  if (!Number.isFinite(parsed) || parsed <= 0) return null;
  return Math.min(max, Math.max(1, parsed));
}
