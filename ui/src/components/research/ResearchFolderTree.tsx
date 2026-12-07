import React, { useMemo, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  Folder,
  FolderOpen,
  FolderPlus,
  Pencil,
  Trash2,
} from 'lucide-react';
import { useI18n } from '../../i18n';

export interface FolderTreeItem<TId extends string | number = number> {
  id: TId;
  folder: string;
}

interface TreeNode<T extends FolderTreeItem<TId>, TId extends string | number = T['id']> {
  name: string;
  fullPath: string;
  children: TreeNode<T, TId>[];
  items: T[];
  totalCount: number;
}

interface ResearchFolderTreeProps<T extends FolderTreeItem<TId>, TId extends string | number = T['id']> {
  scope: 'presets' | 'runs' | 'study-sets' | 'spots';
  folders: string[];
  items: T[];
  renderItem: (item: T) => React.ReactNode;
  onCreateSubfolder: (parentPath: string) => void;
  onRenameFolder: (fullPath: string) => void;
  onDeleteFolder: (fullPath: string) => void;
  onDropItemToFolder: (itemId: TId, targetFolder: string) => void;
  emptyText: string;
}

function normFolder(raw?: string | null): string {
  return (raw ?? '')
    .replace(/\\/g, '/')
    .split('/')
    .map((s) => s.trim())
    .filter((s) => s && s !== '.' && s !== '..')
    .join('/');
}

export function ResearchFolderTree<T extends FolderTreeItem<TId>, TId extends string | number = T['id']>({
  scope,
  folders,
  items,
  renderItem,
  onCreateSubfolder,
  onRenameFolder,
  onDeleteFolder,
  onDropItemToFolder,
  emptyText,
}: ResearchFolderTreeProps<T, TId>) {
  const { tr } = useI18n();
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  const [dragOverFolder, setDragOverFolder] = useState<string | null>(null);
  const dragMime = `application/x-h2n5-${scope}-id`;

  const { rootItems, rootNodes } = useMemo(() => {
    const nodeMap = new Map<string, TreeNode<T, TId>>();

    const ensureNode = (fullPath: string): TreeNode<T, TId> => {
      const existing = nodeMap.get(fullPath);
      if (existing) return existing;
      const parts = fullPath.split('/');
      const name = parts[parts.length - 1];
      const node: TreeNode<T, TId> = {
        name,
        fullPath,
        children: [],
        items: [],
        totalCount: 0,
      };
      nodeMap.set(fullPath, node);
      if (parts.length > 1) {
        const parentPath = parts.slice(0, -1).join('/');
        const parent = ensureNode(parentPath);
        if (!parent.children.some((c) => c.fullPath === fullPath)) {
          parent.children.push(node);
        }
      }
      return node;
    };

    for (const f of folders) {
      const n = normFolder(f);
      if (n) ensureNode(n);
    }

    const roots: T[] = [];
    for (const item of items) {
      const nf = normFolder(item.folder);
      if (!nf) {
        roots.push(item);
      } else {
        ensureNode(nf).items.push(item);
      }
    }

    const topNodes: TreeNode<T, TId>[] = [];
    for (const node of nodeMap.values()) {
      if (!node.fullPath.includes('/')) {
        topNodes.push(node);
      }
    }

    const sortAndCount = (node: TreeNode<T, TId>): number => {
      node.children.sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: 'base' }));
      let sum = node.items.length;
      for (const ch of node.children) {
        sum += sortAndCount(ch);
      }
      node.totalCount = sum;
      return sum;
    };

    topNodes.sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: 'base' }));
    for (const n of topNodes) sortAndCount(n);

    return { rootItems: roots, rootNodes: topNodes };
  }, [folders, items]);

  const toggleCollapse = (path: string) => {
    setCollapsed((prev) => ({ ...prev, [path]: !prev[path] }));
  };

  const handleDragOver = (e: React.DragEvent, targetPath: string) => {
    if (!e.dataTransfer.types.includes(dragMime)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
    if (dragOverFolder !== targetPath) setDragOverFolder(targetPath);
  };

  const handleDrop = (e: React.DragEvent, targetPath: string) => {
    const rawId = e.dataTransfer.getData(dragMime);
    setDragOverFolder(null);
    if (!rawId) return;
    e.preventDefault();
    if (scope === 'study-sets') {
      onDropItemToFolder(rawId as TId, targetPath);
      return;
    }
    const numId = Number(rawId);
    if (Number.isFinite(numId) && numId > 0) {
      onDropItemToFolder(numId as TId, targetPath);
    }
  };

  const wrapDraggable = (item: T) => (
    <div
      key={item.id}
      style={{ minWidth: 0 }}
      draggable
      onDragStart={(e) => {
        e.dataTransfer.setData(dragMime, String(item.id));
        e.dataTransfer.effectAllowed = 'move';
      }}
      onDragEnd={() => setDragOverFolder(null)}
    >
      {renderItem(item)}
    </div>
  );

  const renderNode = (node: TreeNode<T>, depth: number): React.ReactNode => {
    const isCollapsed = Boolean(collapsed[node.fullPath]);
    const isDropOver = dragOverFolder === node.fullPath;
    return (
      <div key={node.fullPath} className="res-folder-branch">
        <div
          className={`res-folder-row ${isDropOver ? 'drop-over' : ''}`}
          style={{ paddingLeft: 4 + Math.min(depth, 4) * 5 }}
          onDragOver={(e) => handleDragOver(e, node.fullPath)}
          onDragLeave={(e) => {
            if (e.relatedTarget && e.currentTarget.contains(e.relatedTarget as Node)) return;
            if (dragOverFolder === node.fullPath) setDragOverFolder(null);
          }}
          onDrop={(e) => handleDrop(e, node.fullPath)}
        >
          <button
            type="button"
            className="res-folder-toggle"
            onClick={() => toggleCollapse(node.fullPath)}
            title={node.fullPath}
          >
            {isCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
            {isCollapsed ? (
              <Folder size={13} style={{ color: 'var(--accent)', flex: 'none' }} />
            ) : (
              <FolderOpen size={13} style={{ color: 'var(--accent)', flex: 'none' }} />
            )}
            <span className="res-folder-name">{node.name}</span>
            <span className="res-folder-count">{node.totalCount}</span>
          </button>
          <div className="res-folder-actions">
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              onClick={(e) => {
                e.stopPropagation();
                onCreateSubfolder(node.fullPath);
              }}
              title={tr(`Создать подпапку в «${node.name}»`, `Create subfolder inside "${node.name}"`)}
              aria-label={tr(`Подпапка в ${node.name}`, `Subfolder in ${node.name}`)}
            >
              <FolderPlus size={11} />
            </button>
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              onClick={(e) => {
                e.stopPropagation();
                onRenameFolder(node.fullPath);
              }}
              title={tr(`Переименовать папку «${node.name}»`, `Rename folder "${node.name}"`)}
              aria-label={tr(`Переименовать ${node.name}`, `Rename ${node.name}`)}
            >
              <Pencil size={11} />
            </button>
            <button
              type="button"
              className="pd-btn xs ghost-danger icon-only"
              onClick={(e) => {
                e.stopPropagation();
                onDeleteFolder(node.fullPath);
              }}
              title={tr(
                `Удалить папку «${node.name}» (содержимое поднимется на уровень выше)`,
                `Delete folder "${node.name}" (items move up to parent)`
              )}
              aria-label={tr(`Удалить папку ${node.name}`, `Delete folder ${node.name}`)}
            >
              <Trash2 size={11} />
            </button>
          </div>
        </div>

        {!isCollapsed ? (
          <div className="res-folder-children" style={{ paddingLeft: 5 }}>
            {node.children.map((ch) => renderNode(ch, depth + 1))}
            {node.items.length > 0 ? (
              <div className="res-folder-items" style={{ marginTop: 2 }}>
                {node.items.map(wrapDraggable)}
              </div>
            ) : node.children.length === 0 ? (
              <div className="faint" style={{ fontSize: 11, padding: '3px 8px' }}>
                {tr('Пусто (перетащите сюда элемент)', 'Empty (drag item here)')}
              </div>
            ) : null}
          </div>
        ) : null}
      </div>
    );
  };

  if (rootNodes.length === 0 && rootItems.length === 0) {
    return (
      <div className="faint" style={{ fontSize: 11.5, padding: '4px 6px', lineHeight: 1.4 }}>
        {emptyText}
      </div>
    );
  }

  return (
    <div className="res-folder-tree">
      {rootNodes.map((n) => renderNode(n, 0))}
      <div
        className={`res-root-dropzone ${dragOverFolder === '' ? 'drop-over' : ''}`}
        onDragOver={(e) => handleDragOver(e, '')}
        onDragLeave={(e) => {
          if (e.relatedTarget && e.currentTarget.contains(e.relatedTarget as Node)) return;
          if (dragOverFolder === '') setDragOverFolder(null);
        }}
        onDrop={(e) => handleDrop(e, '')}
      >
        {rootNodes.length > 0 && dragOverFolder === '' ? (
          <div className="res-root-drop-hint">
            {tr('Отпустите, чтобы переместить в корень', 'Drop here to move to root')}
          </div>
        ) : null}
        {rootItems.length > 0 ? (
          <div className="res-folder-items">
            {rootItems.map(wrapDraggable)}
          </div>
        ) : null}
      </div>
    </div>
  );
}
