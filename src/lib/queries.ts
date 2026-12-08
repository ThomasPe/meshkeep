import { QueryClient, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useCallback, useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { toast } from 'sonner';
import i18n from '@/i18n';
import { getBackend } from '@/lib/backend';
import { sortFolderTree } from '@/lib/folderOrder';
import { forgetAllFileThumbs } from '@/lib/thumbs/files';
import { kickThumbQueue, useThumbs } from '@/lib/thumbs/queue';
import type { AiSettings, BatchUpdate, FolderNode, ImportRequest, ListQuery, McpSettings, Project, ProjectSummary, ThumbLocation, UpdateMetadata, PromoteItem, NetworkSettings } from '@/lib/types';

export const queryClient = new QueryClient({ defaultOptions: { queries: { staleTime: 10_000, retry: false, refetchOnWindowFocus: false } } });

export const keys = {
  appInfo: ['appInfo'] as const,
  roots: ['roots'] as const,
  projects: (q: ListQuery) => ['projects', q] as const,
  project: (id: string) => ['project', id] as const,
  pictures: (id: string) => ['project', id, 'pictures'] as const,
  fileThumbs: (id: string) => ['project', id, 'fileThumbs'] as const,
  tags: (rootId: string | null) => ['tags', rootId] as const,
  facets: (rootId: string | null) => ['facets', rootId] as const,
  thumbLocation: ['thumbLocation'] as const,
  tree: (rootId: string) => ['tree', rootId] as const,
  stats: ['stats'] as const,
  ignore: ['ignore'] as const,
  thumbStats: ['thumbStats'] as const,
  containers: ['containers'] as const,
  collections: ['collections'] as const,
  smart: ['smart'] as const,
  smartProjects: (id: string, q: ListQuery) => ['smartProjects', id, q] as const,
  inbox: (rootId: string) => ['inbox', rootId] as const,
  ai: ['ai'] as const,
  network: ['network'] as const,
  mcp: ['mcp'] as const,
  mcpStatus: ['mcpStatus'] as const,
  mcpAudit: (limit: number) => ['mcpAudit', limit] as const,
};

export const useAppInfo = () => useQuery({ queryKey: keys.appInfo, queryFn: async () => (await getBackend()).appInfo(), staleTime: Infinity });
export const useRoots = () => useQuery({ queryKey: keys.roots, queryFn: async () => (await getBackend()).getRoots() });
export const useProjects = (q: ListQuery) => useQuery({ queryKey: keys.projects(q), queryFn: async () => (await getBackend()).listProjects(q), placeholderData: (prev) => prev });
export const useProject = (id: string | null) => useQuery({ queryKey: keys.project(id ?? ''), queryFn: async () => (await getBackend()).getProject(id!), enabled: !!id });
/** Photos inside the project's 3MF files; asked only when there is a 3MF to look into. */
export const useEmbeddedPictures = (p: Project | null | undefined) => useQuery({ queryKey: keys.pictures(p?.id ?? ''), queryFn: async () => (await getBackend()).embeddedPictures(p!.id), enabled: !!p && !p.offline && p.files.some((f) => /\.3mf$/i.test(f.rel_path)) });
export const useTagCounts = (rootId: string | null = null) => useQuery({ queryKey: keys.tags(rootId), queryFn: async () => (await getBackend()).tagCounts(rootId) });
export const useFacets = (rootId: string | null = null) => useQuery({ queryKey: keys.facets(rootId), queryFn: async () => (await getBackend()).facets(rootId) });
export const useThumbLocation = () => useQuery({ queryKey: keys.thumbLocation, queryFn: async () => (await getBackend()).getThumbLocation() });
/** The folder tree in display order (see `sortFolderTree`); it follows the UI language. */
export function useFolderTree(rootId: string) {
  const lang = useTranslation().i18n.language;
  const select = useCallback((tree: FolderNode[]) => sortFolderTree(tree, lang), [lang]);
  return useQuery({ queryKey: keys.tree(rootId), queryFn: async () => (await getBackend()).folderTree(rootId), select });
}
export const useLibraryStats = () => useQuery({ queryKey: keys.stats, queryFn: async () => (await getBackend()).libraryStats() });
export const useIgnorePatterns = () => useQuery({ queryKey: keys.ignore, queryFn: async () => (await getBackend()).getIgnorePatterns() });
export const useContainerDirs = () => useQuery({ queryKey: keys.containers, queryFn: async () => (await getBackend()).getContainerDirs() });

export function invalidateLibrary(qc: QueryClient) {
  qc.invalidateQueries({ queryKey: ['projects'] });
  qc.invalidateQueries({ queryKey: ['creatorSuggestions'] });
  qc.invalidateQueries({ queryKey: ['hints'] });
  // a rescan can change a project's sidecar state and stamp (edited or removed outside the app)
  qc.invalidateQueries({ queryKey: ['project'] });
  qc.invalidateQueries({ queryKey: ['smartProjects'] });
  qc.invalidateQueries({ queryKey: ['inbox'] });
  qc.invalidateQueries({ queryKey: ['tags'] });
  qc.invalidateQueries({ queryKey: ['facets'] });
  qc.invalidateQueries({ queryKey: ['tree'] });
  qc.invalidateQueries({ queryKey: keys.stats });
  qc.invalidateQueries({ queryKey: keys.roots });
  qc.invalidateQueries({ queryKey: keys.thumbStats });
}

/**
 * Patches one project in every cached list and detail query (favorite toggles, thumbnails).
 * A manual write counts as fresh data for React Query and clears the "invalidated" flag; a
 * list that is not on screen would then never refetch after an import or rename while the
 * thumbnail queue keeps patching it. The flag is put back on those queries.
 */
export function patchProject(qc: QueryClient, id: string, patch: Partial<ProjectSummary> & Partial<Project>) {
  const cache = qc.getQueryCache();
  const stale = [...cache.findAll({ queryKey: ['projects'] }), ...cache.findAll({ queryKey: ['smartProjects'] }), ...cache.findAll({ queryKey: keys.project(id) })].filter((q) => q.state.isInvalidated);
  // a smart collection is a list of the same projects (#125): without it the star of a card
  // in there never changed, and the next click sent the same value again
  for (const queryKey of [['projects'], ['smartProjects']]) qc.setQueriesData<ProjectSummary[]>({ queryKey }, (list) => list?.map((p) => (p.id === id ? { ...p, ...patch } : p)));
  qc.setQueryData<Project>(keys.project(id), (p) => (p ? { ...p, ...patch } : p));
  for (const q of stale) q.invalidate();
}

/**
 * Subscribes once to backend events and keeps the query cache fresh. Scans the backend starts
 * on its own report through `onScan` and end with `onScanEnd`: the catch-up of watched folders
 * at start (`startup`) or when a watcher starts later (`catchup`: a folder switched to watch
 * mode, a drive that is back), and the repair after a project folder or file turned out to be
 * gone (`resync`), which also tells the user why the library just changed.
 */
export function useBackendEvents(onScan?: (rootId: string, found: number) => void, onScanEnd?: (rootId: string) => void) {
  const qc = useQueryClient();
  useEffect(() => {
    let dead = false;
    const unlisten: Array<() => void> = [];
    let flush: ReturnType<typeof setTimeout> | null = null;
    getBackend().then(async (b) => {
      const a = await b.onLibraryChanged((e) => {
        invalidateLibrary(qc);
        qc.invalidateQueries({ queryKey: ['mcpAudit'] });
        if (e.reason === 'rename' && e.oldId) qc.removeQueries({ queryKey: keys.project(e.oldId) });
        if (e.reason === 'delete' && e.oldId) qc.removeQueries({ queryKey: keys.project(e.oldId) });
        if (e.reason === 'move') for (const id of e.oldIds ?? []) qc.removeQueries({ queryKey: keys.project(id) });
        if (e.reason === 'thumbs_cleared') { useThumbs.setState({ fresh: {} }); forgetAllFileThumbs(); }
        if ((e.reason === 'startup' || e.reason === 'resync' || e.reason === 'catchup') && e.rootId) onScanEnd?.(e.rootId);
        if (e.reason === 'resync' && e.report) toast.info(i18n.t('library.changedOutside'), { description: i18n.t('library.changedOutsideHint', { count: e.report.projects }), duration: 10_000 });
        void kickThumbQueue();
      });
      const c = await b.onProjectChanged((e) => { qc.invalidateQueries({ queryKey: keys.project(e.projectId) }); qc.invalidateQueries({ queryKey: ['mcpAudit'] }); qc.invalidateQueries({ queryKey: ['projects'] }); qc.invalidateQueries({ queryKey: ['smartProjects'] }); qc.invalidateQueries({ queryKey: ['tags'] }); qc.invalidateQueries({ queryKey: ['facets'] }); qc.invalidateQueries({ queryKey: keys.stats }); void kickThumbQueue(); });
      const s = await b.onScanProgress((p) => onScan?.(p.root_id, p.projects_found));
      const d = await b.onCollectionsChanged(() => { qc.invalidateQueries({ queryKey: keys.collections }); qc.invalidateQueries({ queryKey: keys.smart }); qc.invalidateQueries({ queryKey: ['projects'] }); qc.invalidateQueries({ queryKey: ['smartProjects'] }); });
      const i = await b.onInboxChanged((e) => { qc.invalidateQueries({ queryKey: keys.inbox(e.rootId) }); });
      const w = await b.onWatchError(() => { qc.invalidateQueries({ queryKey: keys.roots }); toast.warning(i18n.t('status.watchError'), { description: i18n.t('settings.rootProblem.not_watched'), duration: 12_000 }); });
      if (dead) { a(); c(); s(); d(); i(); w(); return; }
      unlisten.push(a, c, s, d, i, w);
      // the catch-up scan at start runs while the window loads: if it ended before anyone
      // listened here, its event is gone and the first lists may predate it
      invalidateLibrary(qc);
    });
    // Thumbnails: patch cards as PNGs land, and refetch lists once a batch settles.
    import('@/lib/thumbs/queue').then(({ startThumbnails }) => {
      if (dead) return;
      startThumbnails((projectId, key) => {
        patchProject(qc, projectId, { thumb: key });
        if (flush) clearTimeout(flush);
        flush = setTimeout(() => { qc.invalidateQueries({ queryKey: keys.thumbStats }); }, 800);
      });
    });
    return () => { dead = true; unlisten.forEach((u) => u()); if (flush) clearTimeout(flush); };
  }, [qc, onScan, onScanEnd]);
}

/** META-6: one metadata change for a multi-selection; the backend emits per-project events. */
export function useBatchUpdate() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async ({ ids, update }: { ids: string[]; update: BatchUpdate }) => (await getBackend()).batchUpdateMetadata(ids, update),
    onSettled: () => { qc.invalidateQueries({ queryKey: ['projects'] }); qc.invalidateQueries({ queryKey: ['project'] }); qc.invalidateQueries({ queryKey: ['tags'] }); qc.invalidateQueries({ queryKey: ['facets'] }); qc.invalidateQueries({ queryKey: ['smartProjects'] }); },
  });
}

export function useSetThumbLocation() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (location: ThumbLocation) => (await getBackend()).setThumbLocation(location),
    onSuccess: (l) => qc.setQueryData(keys.thumbLocation, l),
  });
}

/** Favorite toggle, optimistic in every list. */
export function useSetFavorite() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async ({ id, favorite }: { id: string; favorite: boolean }) => (await getBackend()).setFavorite(id, favorite),
    onMutate: ({ id, favorite }) => { patchProject(qc, id, { favorite }); },
    onError: (_e, { id, favorite }) => { patchProject(qc, id, { favorite: !favorite }); },
    // a smart collection of favorites gains or loses the project
    onSettled: () => { qc.invalidateQueries({ queryKey: keys.stats }); qc.invalidateQueries({ queryKey: ['smartProjects'] }); },
  });
}

export function useRenameProject() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async ({ id, name }: { id: string; name: string }) => (await getBackend()).renameProject(id, name),
    onSuccess: (project, { id }) => { qc.removeQueries({ queryKey: keys.project(id) }); qc.setQueryData(keys.project(project.id), project); invalidateLibrary(qc); },
  });
}

export function useDeleteProject() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (id: string) => (await getBackend()).deleteProject(id),
    onSuccess: (_r, id) => { qc.removeQueries({ queryKey: keys.project(id) }); invalidateLibrary(qc); },
  });
}

export function useDeleteFile() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async ({ id, relPath }: { id: string; relPath: string }) => (await getBackend()).deleteFile(id, relPath),
    onSuccess: (project, { id }) => { if (project) qc.setQueryData(keys.project(id), project); else qc.removeQueries({ queryKey: keys.project(id) }); invalidateLibrary(qc); },
  });
}

export const useThumbStats = () => useQuery({ queryKey: keys.thumbStats, queryFn: async () => (await getBackend()).thumbStats(), refetchInterval: (q) => ((q.state.data?.pending ?? 0) > 0 ? 3000 : false) });

/** Optimistic metadata update: the list and the project reflect the change at once; on failure the cache rolls back. */
export function useUpdateMetadata() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async ({ id, update }: { id: string; update: UpdateMetadata }) => (await getBackend()).updateMetadata(id, update),
    onMutate: async ({ id, update }) => {
      await qc.cancelQueries({ queryKey: keys.project(id) });
      const prev = qc.getQueryData<Project>(keys.project(id));
      if (prev) qc.setQueryData<Project>(keys.project(id), { ...prev, tags: update.tags ?? prev.tags, title: update.title ?? prev.title, creator: update.creator ?? prev.creator });
      return { prev };
    },
    onError: (_e, { id }, ctx) => { if (ctx?.prev) qc.setQueryData(keys.project(id), ctx.prev); },
    onSuccess: (project) => { qc.setQueryData(keys.project(project.id), project); qc.invalidateQueries({ queryKey: ['projects'] }); qc.invalidateQueries({ queryKey: ['smartProjects'] }); qc.invalidateQueries({ queryKey: ['tags'] }); qc.invalidateQueries({ queryKey: ['facets'] }); },
  });
}

// ---- D3: collections, smart collections, inbox, import ----------------------------------

export const useCollections = () => useQuery({ queryKey: keys.collections, queryFn: async () => (await getBackend()).getCollections() });
export const useSmartCollections = () => useQuery({ queryKey: keys.smart, queryFn: async () => (await getBackend()).getSmartCollections() });
export const useSmartProjects = (id: string | null, overrides: ListQuery) => useQuery({ queryKey: keys.smartProjects(id ?? '', overrides), queryFn: async () => (await getBackend()).listSmartCollection(id!, overrides), enabled: !!id, placeholderData: (prev) => prev });
export const useInbox = (rootId: string | null) => useQuery({ queryKey: keys.inbox(rootId ?? ''), queryFn: async () => (await getBackend()).listInbox(rootId!), enabled: !!rootId });

function useCollectionMutation<TArgs, TOut>(fn: (b: Awaited<ReturnType<typeof getBackend>>, args: TArgs) => Promise<TOut>) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (args: TArgs) => fn(await getBackend(), args),
    onSuccess: () => { qc.invalidateQueries({ queryKey: keys.collections }); qc.invalidateQueries({ queryKey: keys.smart }); qc.invalidateQueries({ queryKey: ['projects'] }); qc.invalidateQueries({ queryKey: ['smartProjects'] }); },
  });
}
export const useCreateCollection = () => useCollectionMutation((b, name: string) => b.createCollection(name));
export const useRenameCollection = () => useCollectionMutation((b, a: { id: string; name: string }) => b.renameCollection(a.id, a.name));
export const useDeleteCollection = () => useCollectionMutation((b, id: string) => b.deleteCollection(id));
export const useAddToCollection = () => useCollectionMutation((b, a: { id: string; projectIds: string[] }) => b.addToCollection(a.id, a.projectIds));
export const useRemoveFromCollection = () => useCollectionMutation((b, a: { id: string; projectIds: string[] }) => b.removeFromCollection(a.id, a.projectIds));
export const useReorderCollection = () => useCollectionMutation((b, a: { id: string; order: string[] }) => b.reorderCollection(a.id, a.order));
export const useCreateSmartCollection = () => useCollectionMutation((b, a: { name: string; query: ListQuery }) => b.createSmartCollection(a.name, a.query));
export const useRenameSmartCollection = () => useCollectionMutation((b, a: { id: string; name: string }) => b.updateSmartCollection(a.id, a.name));
export const useDeleteSmartCollection = () => useCollectionMutation((b, id: string) => b.deleteSmartCollection(id));

export const useProjectHints = (id: string | null, enabled = true) => useQuery({ queryKey: ['hints', id ?? ''], queryFn: async () => (await getBackend()).projectHints(id!), enabled: !!id && enabled, staleTime: 60_000 });
export const useCreatorSuggestions = (enabled: boolean) => useQuery({ queryKey: ['creatorSuggestions'], queryFn: async () => (await getBackend()).creatorSuggestions(), enabled, staleTime: 30_000 });

type MoveArgs = { projectIds: string[]; rootId: string; destRel: string };
const afterMove = (qc: QueryClient, report: { moved: { id: string }[] }, a: MoveArgs) => { const kept = new Set(report.moved.map((p) => p.id)); for (const id of a.projectIds) if (!kept.has(id)) qc.removeQueries({ queryKey: keys.project(id) }); invalidateLibrary(qc); };
export function useMoveProjects() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (a: MoveArgs) => (await getBackend()).moveProjects(a.projectIds, a.rootId, a.destRel),
    onSuccess: (report, a) => afterMove(qc, report, a),
  });
}
/**
 * The same move outside a component's lifetime: the Undo of a toast outlives what offered it
 * (the details page reads the project again under its new id and drops its dialogs meanwhile).
 */
export async function moveProjectsDetached(qc: QueryClient, a: MoveArgs) {
  const report = await (await getBackend()).moveProjects(a.projectIds, a.rootId, a.destRel);
  afterMove(qc, report, a);
  return report;
}

export function usePromoteInboxEach() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (a: { rootId: string; items: PromoteItem[] }) => (await getBackend()).promoteInboxEach(a.rootId, a.items),
    onSuccess: (_r, a) => { invalidateLibrary(qc); qc.invalidateQueries({ queryKey: keys.inbox(a.rootId) }); },
  });
}

export function usePromoteInbox() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (a: { rootId: string; files: string[]; name: string }) => (await getBackend()).promoteInbox(a.rootId, a.files, a.name),
    onSuccess: (project) => { qc.setQueryData(keys.project(project.id), project); invalidateLibrary(qc); },
  });
}
export function useDeleteInboxFile() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (a: { rootId: string; name: string }) => (await getBackend()).deleteInboxFile(a.rootId, a.name),
    onSuccess: (_r, a) => { qc.invalidateQueries({ queryKey: keys.inbox(a.rootId) }); },
  });
}
export function useExecuteImport() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (request: ImportRequest) => (await getBackend()).executeImport(request),
    onSuccess: () => invalidateLibrary(qc),
  });
}

// ---- AI assistance (ADR-0003) ---------------------------------------------------------------

export const useNetworkSettings = () => useQuery({ queryKey: keys.network, queryFn: async () => (await getBackend()).getNetworkSettings() });
export function useSetNetworkSettings() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (settings: NetworkSettings) => (await getBackend()).setNetworkSettings(settings),
    onSuccess: (s) => qc.setQueryData(keys.network, s),
  });
}
export const useMcpSettings = () => useQuery({ queryKey: keys.mcp, queryFn: async () => (await getBackend()).getMcpSettings() });
export const useMcpStatus = (enabled: boolean) => useQuery({ queryKey: keys.mcpStatus, queryFn: async () => (await getBackend()).mcpStatus(), refetchInterval: enabled ? 5000 : false });
/** What agents changed over MCP (#103); refetched while the server runs, and whenever the library changes. */
export const useMcpAudit = (limit: number, live: boolean) => useQuery({ queryKey: keys.mcpAudit(limit), queryFn: async () => (await getBackend()).mcpAudit(limit, 0), refetchInterval: live ? 5000 : false, placeholderData: (prev) => prev });
export function useClearMcpAudit() {
  const qc = useQueryClient();
  return useMutation({ mutationFn: async () => (await getBackend()).clearMcpAudit(), onSuccess: () => qc.invalidateQueries({ queryKey: ['mcpAudit'] }) });
}
export function useSetMcpSettings() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (settings: McpSettings) => (await getBackend()).setMcpSettings(settings),
    onSuccess: (s) => { qc.setQueryData(keys.mcp, s); qc.invalidateQueries({ queryKey: keys.mcpStatus }); },
  });
}
export function useRegenerateMcpToken() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async () => (await getBackend()).regenerateMcpToken(),
    onSuccess: (s) => { qc.setQueryData(keys.mcp, s); qc.invalidateQueries({ queryKey: keys.mcpStatus }); },
  });
}
export const useAiSettings = () => useQuery({ queryKey: keys.ai, queryFn: async () => (await getBackend()).getAiSettings() });

export function useSetAiSettings() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (settings: AiSettings) => (await getBackend()).setAiSettings(settings),
    onSuccess: (view) => qc.setQueryData(keys.ai, view),
  });
}

export function useSetAiKey() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (key: string | null) => (await getBackend()).setAiKey(key),
    onSuccess: () => qc.invalidateQueries({ queryKey: keys.ai }),
  });
}

/**
 * "Reload" after a save conflict (rule 2): reads the project from its folder, not from the
 * index, so the values on screen are the ones the new stamp belongs to. With the index's
 * values and the file's stamp, the next save would pass the stamp check and write the old
 * values over what the other program wrote. Rejects when the folder cannot be read; the
 * project is then asked for the usual way, so the page does not keep a stale answer.
 */
export function useReloadProject() {
  const qc = useQueryClient();
  return async (id: string) => {
    try {
      const project = await (await getBackend()).reloadProject(id);
      qc.setQueryData(keys.project(id), project);
      for (const queryKey of [['projects'], ['smartProjects'], ['tags'], ['facets']]) void qc.invalidateQueries({ queryKey });
    } catch (e) {
      void qc.invalidateQueries({ queryKey: keys.project(id) });
      throw e;
    }
  };
}

/** A suggestion is a read: nothing is written until the user applies it through `useUpdateMetadata`. */
export function useFetchModelPage() {
  return useMutation({ mutationFn: async (projectId: string) => (await getBackend()).fetchModelPage(projectId) });
}
export function useFetchModelPages() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: async (projectIds: string[]) => (await getBackend()).fetchModelPages(projectIds),
    onSettled: () => { qc.invalidateQueries({ queryKey: ['creatorSuggestions'] }); qc.invalidateQueries({ queryKey: ['hints'] }); },
  });
}
export function useSuggestMetadata() {
  return useMutation({ mutationFn: async (projectId: string) => (await getBackend()).suggestMetadata(projectId) });
}
