import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, ExternalLink, Folder, Star } from 'lucide-react';
import type { HandBookmarkDto, HandBookmarkFolderDto } from '../../api/types';
import { useI18n } from '../../i18n';
import { registerEscapeHandler } from '../../utils/escapeStack';

export interface HandRowContextMenuState {
  x: number;
  y: number;
  handUid: number;
  targetPlayerId?: number | null;
}

interface HandRowContextMenuProps {
  menu: HandRowContextMenuState | null;
  onClose: () => void;
  starredMap?: Map<number, HandBookmarkDto>;
  starredFolders?: HandBookmarkFolderDto[];
  onToggleStar?: (handUid: number, targetPlayerId?: number | null) => Promise<void> | void;
  onAssignStarFolder?: (
    handUid: number,
    folderId: number | null,
    targetPlayerId?: number | null
  ) => Promise<void> | void;
  onPopout?: () => void;
}

export const HandRowContextMenu: React.FC<HandRowContextMenuProps> = ({
  menu,
  onClose,
  starredMap,
  starredFolders = [],
  onToggleStar,
  onAssignStarFolder,
  onPopout,
}) => {
  const { tr } = useI18n();
  const menuRef = useRef<HTMLDivElement | null>(null);
  const [pos, setPos] = useState<{ left: number; top: number }>({ left: 0, top: 0 });

  useLayoutEffect(() => {
    if (!menu) return;
    const el = menuRef.current;
    const pad = 8;
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const w = el ? el.offsetWidth : 210;
    const h = el ? el.offsetHeight : 140;
    const clampedH = Math.min(h, Math.max(80, vh - pad * 2));
    const left = Math.max(pad, Math.min(menu.x, vw - w - pad));
    const top = Math.max(pad, Math.min(menu.y, vh - clampedH - pad));
    setPos({ left, top });
  }, [menu]);

  useEffect(() => {
    if (!menu) return;
    const unregEsc = registerEscapeHandler(onClose);
    const onPointerDown = (e: MouseEvent | PointerEvent) => {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        onClose();
      }
    };
    const onScroll = (e: Event) => {
      if (e.target instanceof Node && menuRef.current?.contains(e.target)) {
        return;
      }
      onClose();
    };
    const onDismiss = () => onClose();
    window.addEventListener('mousedown', onPointerDown, true);
    window.addEventListener('scroll', onScroll, true);
    window.addEventListener('blur', onDismiss);
    return () => {
      unregEsc();
      window.removeEventListener('mousedown', onPointerDown, true);
      window.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('blur', onDismiss);
    };
  }, [menu, onClose]);

  if (!menu) return null;

  const bookmark = starredMap?.get(menu.handUid);
  const isStarred = Boolean(bookmark);
  const showFolders =
    Boolean(onAssignStarFolder) && (starredFolders.length > 0 || bookmark?.folder_id != null);

  if (!onToggleStar && !showFolders && !onPopout) return null;

  return createPortal(
    <div
      ref={menuRef}
      className="pd-hand-ctx-menu"
      data-testid="hand-row-context-menu"
      role="menu"
      style={{ left: pos.left, top: pos.top }}
      onContextMenu={(e) => e.preventDefault()}
    >
      {onToggleStar ? (
        <button
          type="button"
          role="menuitem"
          className={`pd-hand-ctx-item ${isStarred ? 'is-active' : ''}`}
          onClick={() => {
            void onToggleStar(menu.handUid, menu.targetPlayerId ?? null);
            onClose();
          }}
        >
          <Star size={13} fill={isStarred ? 'currentColor' : 'none'} />
          <span>
            {isStarred
              ? tr('Убрать из избранного', 'Remove bookmark')
              : tr('Отметить раздачу ★', 'Bookmark hand ★')}
          </span>
        </button>
      ) : null}

      {showFolders && onAssignStarFolder ? (
        <>
          <div className="pd-hand-ctx-sep" />
          <div className="pd-hand-ctx-label">{tr('В папку', 'Folder')}</div>
          {bookmark?.folder_id != null ? (
            <button
              type="button"
              role="menuitem"
              className="pd-hand-ctx-item"
              onClick={() => {
                void onAssignStarFolder(menu.handUid, null, menu.targetPlayerId ?? null);
                onClose();
              }}
            >
              <Folder size={13} />
              <span>{tr('Без папки', 'Unfiled')}</span>
            </button>
          ) : null}
          {starredFolders.map((f) => {
            const active = bookmark?.folder_id === f.folder_id;
            return (
              <button
                key={f.folder_id}
                type="button"
                role="menuitem"
                className={`pd-hand-ctx-item ${active ? 'is-active' : ''}`}
                onClick={() => {
                  void onAssignStarFolder(menu.handUid, f.folder_id, menu.targetPlayerId ?? null);
                  onClose();
                }}
              >
                <Folder size={13} />
                <span className="pd-hand-ctx-text">{f.name}</span>
                {active ? <Check size={12} className="pd-hand-ctx-check" /> : null}
              </button>
            );
          })}
        </>
      ) : null}

      {onPopout ? (
        <>
          {(onToggleStar || showFolders) ? <div className="pd-hand-ctx-sep" /> : null}
          <button
            type="button"
            role="menuitem"
            className="pd-hand-ctx-item"
            onClick={() => {
              onPopout();
              onClose();
            }}
          >
            <ExternalLink size={13} />
            <span>{tr('Открыть в отдельном окне', 'Pop out in separate window')}</span>
          </button>
        </>
      ) : null}
    </div>,
    document.body
  );
};
