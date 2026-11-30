/**
 * Coordinated LIFO Escape-key layer stack so pressing Escape closes ONLY the topmost
 * open UI layer (e.g. PdSelect -> HandViewerModal -> Modal -> Popover -> Inspector Drawer).
 */

type EscapeEntry = {
  id: number;
  handler: () => void;
};

let nextId = 1;
const stack: EscapeEntry[] = [];
let listenerAttached = false;

function onGlobalKeyDown(e: KeyboardEvent) {
  if (e.key !== 'Escape' || stack.length === 0) return;
  const top = stack[stack.length - 1];
  e.preventDefault();
  e.stopPropagation();
  top.handler();
}

export function registerEscapeHandler(handler: () => void): () => void {
  if (typeof window === 'undefined') return () => {};
  if (!listenerAttached) {
    window.addEventListener('keydown', onGlobalKeyDown, true);
    listenerAttached = true;
  }
  const id = nextId++;
  stack.push({ id, handler });
  return () => {
    const idx = stack.findIndex((item) => item.id === id);
    if (idx !== -1) {
      stack.splice(idx, 1);
    }
  };
}
