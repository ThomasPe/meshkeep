import { Search } from 'lucide-react';
import { useCallback, useEffect, useMemo, useRef } from 'react';
import { Group, Panel, Separator, type Layout } from 'react-resizable-panels';
import { useTranslation } from 'react-i18next';
import type { ScanState } from '@/App';
import { Button } from '@/components/ui/button';
import { useImport } from '@/features/import/useImport';
import { useCollectionDialog } from '@/features/library/CollectionDialogs';
import { CreatorSuggestionsView } from '@/features/library/CreatorSuggestionsView';
import { DuplicatesView } from '@/features/library/DuplicatesView';
import { InboxView } from '@/features/library/InboxView';
import { Inspector } from '@/features/library/Inspector';
import { ProjectGrid } from '@/features/library/ProjectGrid';
import { ProjectList } from '@/features/library/ProjectList';
import { SourceUpdateDialog } from '@/features/library/SourceUpdateDialog';
import { Toolbar } from '@/features/library/Toolbar';
import { useLibraryActions } from '@/features/library/useLibraryActions';
import { projectActionItems, type ProjectActionId } from '@/features/library/projectActions';
import { useProjectActions } from '@/features/library/useProjectActions';
import { folderCrumbs } from '@/lib/crumbs';
import { reportError } from '@/lib/errors';
import { useHotkeys } from '@/lib/hotkeys';
import { useCollections, useFacets, useProjects, useReorderCollection, useRoots, useSmartCollections, useSmartProjects, useTagCounts } from '@/lib/queries';
import { navigate } from '@/lib/router';
import { useUi } from '@/lib/store';
import type { ListQuery } from '@/lib/types';

const LAYOUT_KEY = 'mm.library.panels';
type PanelPx = { inspector: number };
/** Panel widths are remembered in pixels, so a different window size keeps the same panels. */
export function loadPanels<T extends object>(key: string): Partial<T> {
  try { const l = JSON.parse(localStorage.getItem(key) ?? 'null'); return l && typeof l === 'object' ? (l as Partial<T>) : {}; } catch { return {}; }
}
export function savePanels(key: string, ids: string[], layout: Layout, groupWidth: number) {
  if (!groupWidth) return;
  const px = (k: string) => Math.round(((layout[k] ?? 0) / 100) * groupWidth);
  try { localStorage.setItem(key, JSON.stringify(Object.fromEntries(ids.map((k) => [k, px(k)])))); } catch { /* ignore */ }
}
export const separatorClass = 'group relative w-1 shrink-0 bg-transparent transition-colors hover:bg-primary/40 data-[separator-active]:bg-primary/60 data-[resize-handle-active]:bg-primary/60';

export function LibraryPage({ scanning, onScanEnd }: { scanning: ScanState; onScanEnd: (rootId: string) => void }) {
  const { t } = useTranslation();
  const { filter, tags, text, creator, license, material, fileType, sort, collectionSort, view, tile, selected, select, toggleTag, clearFilters, setSort, setCollectionSort } = useUi();
  const roots = useRoots();
  const collections = useCollections();
  const smart = useSmartCollections();
  const { scan } = useLibraryActions(onScanEnd);
  const collectionId = filter.kind === 'collection' ? filter.id : null;
  const smartId = filter.kind === 'smart' ? filter.id : null;
  const { actions, dialogs } = useProjectActions({ collectionId });
  const reorder = useReorderCollection();
  const openCollectionDialog = useCollectionDialog((s) => s.open);
  const pickImport = useImport((s) => s.pick);
  const groupRef = useRef<HTMLDivElement | null>(null);
  const panels = useMemo(() => loadPanels<PanelPx>(LAYOUT_KEY), []);

  const rootScoped = filter.kind === 'root' || filter.kind === 'folder' || filter.kind === 'inbox';
  // what the list is ordered by, and what the sort control shows (#130): a collection has its
  // own order, which starts as the manual one; "recently added" is always by date added
  const effectiveSort = filter.kind === 'recent' ? 'added' : filter.kind === 'collection' ? collectionSort : sort;
  const onSort = filter.kind === 'collection' ? setCollectionSort : setSort;
  const query = useMemo<ListQuery>(() => ({
    root_id: rootScoped ? filter.rootId : null,
    path_prefix: filter.kind === 'folder' ? filter.path : null,
    tags,
    text: text || null,
    favorites: filter.kind === 'favorites',
    collection_id: collectionId,
    creator,
    license,
    material,
    file_type: fileType,
    sort: effectiveSort,
    limit: filter.kind === 'recent' ? 200 : null,
  }), [filter, tags, text, creator, license, material, fileType, effectiveSort, rootScoped, collectionId]);
  const special = filter.kind === 'inbox' || filter.kind === 'duplicates' || filter.kind === 'creators';
  const projects = useProjects(special || smartId ? { ...query, limit: 0 } : query);
  const smartOverrides = useMemo<ListQuery>(() => ({ sort, text: text || null }), [sort, text]);
  const smartProjects = useSmartProjects(smartId, smartOverrides);
  const tagCounts = useTagCounts(rootScoped ? filter.rootId : null);
  const facets = useFacets(rootScoped ? filter.rootId : null);
  const list = useMemo(() => (smartId ? smartProjects.data ?? [] : special ? [] : projects.data ?? []), [smartId, smartProjects.data, special, projects.data]);
  const pending = smartId ? smartProjects.isPending : projects.isPending;
  const selectedSet = useMemo(() => new Set(selected), [selected]);
  // A project that left the list while it was selected (an edit ended its membership in a
  // smart collection, it was deleted outside the app) leaves the selection too: the
  // inspector would go on showing it, with Rename and Delete, and the status bar would count
  // it (#132). Only a list that has arrived counts, not the one shown while the next loads.
  const listed = smartId ? smartProjects : projects;
  const arrived = !special && listed.isSuccess && !listed.isFetching && !listed.isPlaceholderData;
  useEffect(() => {
    if (!arrived) return;
    const now = useUi.getState().selected;
    const ids = new Set(list.map((p) => p.id));
    if (now.some((id) => !ids.has(id))) select(now.filter((id) => ids.has(id)));
  }, [arrived, list, select]);

  // An added project goes to the end of the selection, which is where Shift-click takes its
  // range anchor from; after a removal the anchor is the last one still selected.
  const onToggle = useCallback((id: string) => {
    select(selected.includes(id) ? selected.filter((x) => x !== id) : [...selected, id]);
  }, [select, selected]);
  const onSelect = useCallback((id: string, e: React.MouseEvent) => {
    if (e.ctrlKey || e.metaKey) onToggle(id);
    else if (e.shiftKey && selected.length) {
      const ids = list.map((p) => p.id);
      const a = ids.indexOf(selected[selected.length - 1]!), b = ids.indexOf(id);
      select([...new Set([...selected, ...ids.slice(Math.min(a, b), Math.max(a, b) + 1)])]);
    } else select([id]);
  }, [select, selected, list, onToggle]);
  const onOpen = useCallback((id: string) => navigate({ page: 'project', id }), []);

  const rootName = (id: string) => roots.data?.find((r) => r.id === id)?.path.split(/[\\/]/).filter(Boolean).pop() ?? '';
  const filterTitle =
    filter.kind === 'all' ? t('library.all')
    : filter.kind === 'recent' ? t('library.recent')
    : filter.kind === 'favorites' ? t('library.favorites')
    : filter.kind === 'duplicates' ? t('library.duplicates')
    : filter.kind === 'creators' ? t('library.creatorSuggestions')
    : filter.kind === 'folder' ? filter.path.split('/').pop()!
    : filter.kind === 'inbox' ? `${t('inbox.title')} · ${rootName(filter.rootId)}`
    : filter.kind === 'collection' ? collections.data?.find((c) => c.id === filter.id)?.name ?? ''
    : filter.kind === 'smart' ? smart.data?.find((c) => c.id === filter.id)?.name ?? ''
    : rootName(filter.rootId);
  // the folders above the selected one, each a way back up (#73); the folder itself is the title
  const crumbs = filter.kind === 'folder' ? folderCrumbs(filter.rootId, rootName(filter.rootId), filter.path).slice(0, -1) : undefined;
  const activeRoot = rootScoped ? filter.rootId : roots.data?.[0]?.id;
  const filtered = tags.length > 0 || !!text || !!creator || !!license || !!material || !!fileType;
  const single = selected.length === 1 ? list.find((p) => p.id === selected[0]) : undefined;
  // Shortcuts (#68); the rules about text fields and open menus live in `useHotkeys`. Select
  // all works from anywhere on the page; the keys that act on the selection only while the
  // focus is in the project area or nowhere, so Delete or Enter in the folder tree or the
  // inspector keeps meaning what it means there.
  const mainRef = useRef<HTMLElement | null>(null);
  const runAction = (id: ProjectActionId) => {
    const item = projectActionItems(list.filter((p) => selectedSet.has(p.id)), actions, t).find((a) => a.id === id);
    if (!item?.run || item.disabled) return false;
    item.run();
  };
  const inMain = (e: KeyboardEvent) => e.target === document.body || (e.target instanceof Node && !!mainRef.current?.contains(e.target));
  useHotkeys({
    // every project in view, not only the rows the virtual list has rendered
    selectAll: () => { if (special || list.length === 0) return false; select(list.map((p) => p.id)); },
    clearSelection: (e) => { if (!inMain(e) || selected.length === 0) return false; select([]); },
    // the keys do what the menu entry does, and nothing where that entry is disabled (#132):
    // an offline project, or one that is a root folder itself
    delete: (e) => { if (!inMain(e)) return false; return runAction('delete'); },
    rename: (e) => { if (!inMain(e)) return false; return runAction('rename'); },
    // a focused card, row or button answers Enter itself
    open: (e) => { if (!inMain(e) || !single || (e.target instanceof Element && e.target.closest('a, button, summary, [tabindex]'))) return false; onOpen(single.id); },
  });
  const saveSmart = () => openCollectionDialog({ kind: 'createSmart', query: { root_id: query.root_id, path_prefix: query.path_prefix, tags: query.tags, text: query.text, favorites: query.favorites, creator, license, material, file_type: fileType, sort } });
  const onReorder = collectionId && effectiveSort === 'collection' ? (ids: string[]) => reorder.mutate({ id: collectionId, order: ids }, { onError: reportError }) : undefined;

  return (
    <Group orientation="horizontal" className="h-full" elementRef={groupRef} onLayoutChanged={(l) => savePanels(LAYOUT_KEY, ['inspector'], l, groupRef.current?.clientWidth ?? 0)} data-testid="library">
      {dialogs}
      <SourceUpdateDialog />
      <Panel id="main" minSize={360} className="min-w-0">
      {/* the one column never grows past the panel: a wide child (the list's table) scrolls
          inside itself instead of pushing the toolbar and the whole panel sideways (#64) */}
      <main className="grid h-full min-h-0 grid-cols-[minmax(0,1fr)] grid-rows-[auto_minmax(0,1fr)]" ref={mainRef} data-testid="library-main" data-selected-count={selected.length}>
        <Toolbar title={filterTitle} crumbs={crumbs} count={special ? 0 : list.length} onRescan={activeRoot && !special ? () => void scan(activeRoot) : undefined} scanning={!!activeRoot && activeRoot in scanning} sort={effectiveSort} onSort={onSort} sortLocked={filter.kind === 'recent' || special} onImport={() => void pickImport()} onSaveSmart={filtered && !special && filter.kind !== 'collection' && filter.kind !== 'smart' ? saveSmart : undefined} collectionSort={filter.kind === 'collection'} />
        {filter.kind === 'creators' ? (
          <CreatorSuggestionsView />
        ) : filter.kind === 'duplicates' ? (
          <DuplicatesView actions={actions} />
        ) : filter.kind === 'inbox' ? (
          <InboxView rootId={filter.rootId} />
        ) : list.length === 0 && !pending ? (
          <div className="grid place-items-center p-10 text-center text-muted-foreground" data-testid="empty">
            <div className="grid justify-items-center gap-3">
              <span className="grid size-16 place-items-center rounded-[20px] bg-accent text-accent-foreground"><Search className="size-7" /></span>
              <b className="text-base text-foreground">{t('library.empty')}</b>
              <p className="max-w-[40ch] text-sm">{filtered ? t('library.emptyFiltered') : filter.kind === 'favorites' ? t('library.emptyFavorites') : filter.kind === 'collection' ? t('collections.emptyCollection') : filter.kind === 'smart' ? t('collections.emptySmart') : t('library.emptyRoot')}</p>
              {filtered ? <Button variant="outline" onClick={clearFilters}>{t('library.clearFilters')}</Button> : filter.kind !== 'favorites' && filter.kind !== 'collection' && filter.kind !== 'smart' && activeRoot && <Button onClick={() => void scan(activeRoot)}>{t('library.rescan')}</Button>}
            </div>
          </div>
        ) : view === 'grid' ? (
          <ProjectGrid projects={list} tile={tile} selected={selectedSet} onSelect={onSelect} onToggle={onToggle} onOpen={onOpen} onTag={toggleTag} actions={actions} onReorder={onReorder} />
        ) : (
          <ProjectList projects={list} selected={selectedSet} sort={effectiveSort} onSort={onSort} onSelect={onSelect} onOpen={onOpen} onTag={toggleTag} actions={actions} />
        )}
      </main>
      </Panel>
      <Separator className={separatorClass} aria-label={t('common.resizeInspector')} data-testid="resize-inspector" />
      <Panel id="inspector" defaultSize={panels.inspector ?? 320} minSize={260} maxSize={600} className="min-w-0" data-testid="panel-inspector">
        <Inspector selectedIds={selected} visible={list} tagCounts={tagCounts.data ?? []} facets={facets.data} filterTitle={filterTitle} onTag={toggleTag} actions={actions} />
      </Panel>
    </Group>
  );
}
