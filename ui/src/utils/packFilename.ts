const CYR_MAP: Record<string, string> = {
  а: 'a',
  б: 'b',
  в: 'v',
  г: 'g',
  д: 'd',
  е: 'e',
  ё: 'e',
  ж: 'zh',
  з: 'z',
  и: 'i',
  й: 'y',
  к: 'k',
  л: 'l',
  м: 'm',
  н: 'n',
  о: 'o',
  п: 'p',
  р: 'r',
  с: 's',
  т: 't',
  у: 'u',
  ф: 'f',
  х: 'kh',
  ц: 'ts',
  ч: 'ch',
  ш: 'sh',
  щ: 'shch',
  ъ: '',
  ы: 'y',
  ь: '',
  э: 'e',
  ю: 'yu',
  я: 'ya',
};

function sanitizePackSlug(raw?: string): string {
  const input = (raw ?? '').trim();
  if (!input) return 'Pack';
  let out = '';
  for (const ch of input) {
    const low = ch.toLowerCase();
    if (low in CYR_MAP) {
      const mapped = CYR_MAP[low];
      if (mapped) {
        out += ch !== low ? mapped.charAt(0).toUpperCase() + mapped.slice(1) : mapped;
      }
    } else if (/[A-Za-z0-9]/.test(ch)) {
      out += ch;
    } else if (!/[<>:"/\\|?*\x00-\x1f]/.test(ch)) {
      out += '-';
    }
  }
  const collapsed = out.replace(/-+/g, '-').replace(/^-+|-+$/g, '').slice(0, 36).replace(/-+$/g, '');
  return collapsed || 'Pack';
}

function fnv1aHex6(content: string): string {
  let hash = 0x811c9dc5;
  for (let i = 0; i < content.length; i += 1) {
    hash ^= content.charCodeAt(i);
    hash = Math.imul(hash, 0x01000193);
  }
  return (hash >>> 0).toString(16).padStart(8, '0').slice(0, 6);
}

export function buildBulochkaPackFilename(opts: {
  kind: 'Popup' | 'Popups' | 'Config' | 'Presets';
  label?: string;
  contentJson: string;
  date?: Date;
}): string {
  const slug = sanitizePackSlug(opts.label);
  const d = opts.date ?? new Date();
  const yyyy = String(d.getFullYear()).padStart(4, '0');
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  const hash6 = fnv1aHex6(opts.contentJson);
  return `Bulochka-h5_${opts.kind}_${slug}_${yyyy}-${mm}-${dd}_${hash6}.pdpack.json`;
}
