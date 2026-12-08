import type { EmbeddedPicture, AppInfo, PackProgress, PackReport, BatchReport, DiagnosticsReport, BatchUpdate, ConventionReport, ConventionsView, CreatorSuggestions, DuplicateReport, EnrichProgress, EnrichReport, Hints, McpAuditPage, McpSettings, McpStatus, NetworkSettings, PageSuggestion, HashProgress, MoveReport, PromoteItem, PromoteReport, Collection, Facets, ThumbLocation, UpdateInfo, FolderNode, ImportItem, ImportProgress, ImportReport, ImportRequest, InboxFile, LibraryChanged, LibraryRoot, LibraryStats, ListQuery, FileThumb, Project, ProjectSummary, ScanProgress, ScanReport, SmartCollection, SyncMode, TagCount, ThumbJob, ThumbStats, UpdateMetadata, AiSettings, AiSettingsView, AiTestReport, MetadataSuggestion } from '@/lib/types';

export type Unlisten = () => void;

/** Everything the UI needs from the shell. Implemented by Tauri commands and by an in-memory mock. */
export interface Backend {
  readonly kind: 'tauri' | 'mock';
  appInfo(): Promise<AppInfo>;
  getRoots(): Promise<LibraryRoot[]>;
  addRoot(path: string, mode?: SyncMode): Promise<LibraryRoot>;
  removeRoot(id: string): Promise<LibraryRoot>;
  setRootMode(id: string, mode: SyncMode, pollIntervalSecs?: number): Promise<LibraryRoot>;
  scanRoot(id: string): Promise<ScanReport>;
  listProjects(query: ListQuery): Promise<ProjectSummary[]>;
  getProject(id: string): Promise<Project>;
  /**
   * The project read anew from its folder. `getProject` answers from the index, which can be
   * behind the file (nothing has scanned since another program wrote project.yaml): "Reload"
   * after a save conflict needs the values that belong to the new stamp.
   */
  reloadProject(id: string): Promise<Project>;
  tagCounts(rootId?: string | null): Promise<TagCount[]>;
  facets(rootId?: string | null): Promise<Facets>;
  batchUpdateMetadata(projectIds: string[], update: BatchUpdate): Promise<BatchReport>;
  getThumbLocation(): Promise<ThumbLocation>;
  setThumbLocation(location: ThumbLocation): Promise<ThumbLocation>;
  /** OS notification; asks for permission on first use. Resolves false when not shown. */
  notify(title: string, body: string): Promise<boolean>;
  folderTree(rootId: string): Promise<FolderNode[]>;
  libraryStats(rootId?: string | null): Promise<LibraryStats>;
  /** Local creator/license/link hints for one project (META-7 stage 1), best first. */
  projectHints(projectId: string): Promise<Hints>;
  /** Projects without a creator, grouped by the creator the hints propose. */
  creatorSuggestions(): Promise<CreatorSuggestions>;
  dismissCreatorHint(projectId: string, value: string): Promise<void>;
  /** Loads the project's model page (opt-in setting) and returns what it says; cached per session. */
  fetchModelPage(projectId: string): Promise<PageSuggestion>;
  /** Warms the page cache for many projects, one request per second; hints then include the pages. */
  fetchModelPages(projectIds: string[]): Promise<EnrichReport>;
  onEnrichProgress(cb: (p: EnrichProgress) => void): Promise<Unlisten>;
  /** Groups projects that share model files by content (LIB-8); hashes only size-collision candidates. */
  findDuplicates(): Promise<DuplicateReport>;
  onDuplicateProgress(cb: (p: HashProgress) => void): Promise<Unlisten>;
  /** Last lines of the app log with the home directory shortened, for a bug report. */
  logTail(lines: number): Promise<string>;
  /** Writes the diagnostics zip (logs, settings without secrets, environment) into a folder the user picks; null when cancelled. */
  exportDiagnostics(): Promise<DiagnosticsReport | null>;
  /** Opens the folder with the app log in the file manager. */
  openLogDir(): Promise<void>;
  /** Opens an http(s) link in the default browser. */
  openUrl(url: string): Promise<void>;
  readProjectFile(projectId: string, relPath: string): Promise<ArrayBuffer>;
  /** Photos stored inside the project's 3MF files; empty for most projects. */
  embeddedPictures(projectId: string): Promise<EmbeddedPicture[]>;
  readEmbeddedPicture(projectId: string, relPath: string, entry: string): Promise<ArrayBuffer>;
  updateMetadata(projectId: string, update: UpdateMetadata): Promise<Project>;
  revealProject(projectId: string): Promise<void>;
  /** Opens a folder of a root (tree node, inbox) in the file manager. */
  revealFolder(rootId: string, relPath: string): Promise<void>;
  openProjectFile(projectId: string, relPath: string): Promise<void>;
  pickFolder(): Promise<string | null>;
  getIgnorePatterns(): Promise<string[]>;
  setIgnorePatterns(patterns: string[]): Promise<string[]>;
  getContainerDirs(): Promise<string[]>;
  setContainerDirs(names: string[]): Promise<string[]>;
  setFavorite(projectId: string, favorite: boolean): Promise<Project>;
  renameProject(projectId: string, newName: string): Promise<Project>;
  /** Moves project folders into a folder of a root (created when missing); per-project failures. */
  moveProjects(projectIds: string[], rootId: string, destRel: string): Promise<MoveReport>;
  deleteProject(projectId: string): Promise<void>;
  deleteFile(projectId: string, relPath: string): Promise<Project | null>;
  thumbQueue(limit?: number): Promise<ThumbJob[]>;
  thumbStats(): Promise<ThumbStats>;
  /**
   * Stores the picture made for `job`. `null` when the source file has changed since the job
   * was handed out: nothing is stored, and the queue still holds the project (#124).
   */
  storeThumbnail(job: ThumbJob, png: ArrayBuffer): Promise<string | null>;
  storeEmbeddedThumbnail(projectId: string): Promise<string>;
  /** Records that `job` could not be rendered; `false` when its source has changed since (not recorded). */
  thumbnailFailed(job: ThumbJob, reason: string): Promise<boolean>;
  readThumbnail(key: string): Promise<ArrayBuffer>;
  /** VIEW-8: the cached previews of a project's model files (rendered on demand, see `lib/thumbs/files`). */
  fileThumbs(projectId: string): Promise<FileThumb[]>;
  storeFileThumbnail(projectId: string, relPath: string, png: ArrayBuffer): Promise<string>;
  /** A 3MF's own picture of the file; rejects when there is none, so the caller renders instead. */
  storeEmbeddedFileThumbnail(projectId: string, relPath: string): Promise<string>;
  fileThumbnailFailed(projectId: string, relPath: string, reason: string): Promise<void>;
  clearThumbnails(): Promise<void>;
  /** Drops one project's thumbnail (or recorded failure) so the queue renders it again. */
  resetThumbnail(projectId: string): Promise<void>;
  /** VIEW-4: one of the project's images becomes the preview; `null` goes back to automatic. */
  setThumbnailImage(projectId: string, relPath: string | null): Promise<Project>;
  /** VIEW-4: a PNG captured in the viewer becomes the preview (saved inside the project). */
  setViewThumbnail(projectId: string, png: ArrayBuffer): Promise<Project>;
  /** Downloads the cover picture of the project's model page into the project and makes it the preview (opt-in network feature). */
  setPageThumbnail(projectId: string): Promise<Project>;
  pickImportFiles(): Promise<string[]>;
  analyzeImport(paths: string[]): Promise<ImportItem[]>;
  executeImport(request: ImportRequest): Promise<ImportReport>;
  listInbox(rootId: string): Promise<InboxFile[]>;
  promoteInbox(rootId: string, files: string[], name: string): Promise<Project>;
  /** One project per file; failures come back per file instead of aborting the batch. */
  promoteInboxEach(rootId: string, items: PromoteItem[]): Promise<PromoteReport>;
  deleteInboxFile(rootId: string, name: string): Promise<void>;
  getCollections(): Promise<Collection[]>;
  createCollection(name: string): Promise<Collection>;
  renameCollection(id: string, name: string): Promise<Collection>;
  deleteCollection(id: string): Promise<void>;
  addToCollection(id: string, projectIds: string[]): Promise<Collection>;
  removeFromCollection(id: string, projectIds: string[]): Promise<Collection>;
  reorderCollection(id: string, order: string[]): Promise<Collection>;
  getSmartCollections(): Promise<SmartCollection[]>;
  createSmartCollection(name: string, query: ListQuery): Promise<SmartCollection>;
  updateSmartCollection(id: string, name?: string, query?: ListQuery): Promise<SmartCollection>;
  deleteSmartCollection(id: string): Promise<void>;
  listSmartCollection(id: string, overrides?: ListQuery): Promise<ProjectSummary[]>;
  onImportProgress(cb: (p: ImportProgress) => void): Promise<Unlisten>;
  /** LIB-9: pack loose models into a zip per project, or extract a packed project again. */
  packProjects(projectIds: string[]): Promise<PackReport>;
  unpackProjects(projectIds: string[], keepArchive: boolean): Promise<PackReport>;
  onPackProgress(cb: (p: PackProgress) => void): Promise<Unlisten>;
  onCollectionsChanged(cb: () => void): Promise<Unlisten>;
  onInboxChanged(cb: (e: { rootId: string }) => void): Promise<Unlisten>;
  onWatchError(cb: (e: { rootId: string; message: string }) => void): Promise<Unlisten>;
  /** Native file drops (paths). Resolves to a no-op unlistener where unsupported (browser). */
  checkUpdate(): Promise<UpdateInfo>;
  installUpdate(): Promise<void>;
  // AI assistance (ADR-0003): opt-in, key in the OS credential store, suggestions only.
  getNetworkSettings(): Promise<NetworkSettings>;
  setNetworkSettings(settings: NetworkSettings): Promise<NetworkSettings>;
  /** The local MCP server (ADR-0004): settings, a fresh token, and whether it is listening. */
  getMcpSettings(): Promise<McpSettings>;
  setMcpSettings(settings: McpSettings): Promise<McpSettings>;
  regenerateMcpToken(): Promise<McpSettings>;
  mcpStatus(): Promise<McpStatus>;
  /** What agents changed over MCP, newest first, and forgetting that history (#103). */
  mcpAudit(limit: number, offset: number): Promise<McpAuditPage>;
  clearMcpAudit(): Promise<void>;
  /** Library conventions per root (#58): the YAML file, a starter text, and the deviations. */
  getConventions(rootId: string): Promise<ConventionsView>;
  setConventions(rootId: string, text: string): Promise<ConventionsView>;
  starterConventions(): Promise<string>;
  checkConventions(rootId: string): Promise<ConventionReport>;
  getAiSettings(): Promise<AiSettingsView>;
  setAiSettings(settings: AiSettings): Promise<AiSettingsView>;
  /** Stores or (with null / empty) removes the key of the configured provider; resolves to whether it has one now. */
  setAiKey(key: string | null): Promise<boolean>;
  /** One tiny request to prove key, endpoint and model work together. */
  testAi(): Promise<AiTestReport>;
  /** Builds a metadata suggestion for one project; nothing is written. */
  suggestMetadata(projectId: string): Promise<MetadataSuggestion>;
  onFileDrop(cb: (e: { type: 'enter' | 'drop' | 'leave'; paths: string[] }) => void): Promise<Unlisten>;
  onScanProgress(cb: (p: ScanProgress) => void): Promise<Unlisten>;
  onLibraryChanged(cb: (e: LibraryChanged) => void): Promise<Unlisten>;
  onProjectChanged(cb: (e: { projectId: string }) => void): Promise<Unlisten>;
}

export const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
export const forceMock = typeof location !== 'undefined' && new URLSearchParams(location.search).has('mock');

let instance: Promise<Backend> | null = null;
export function getBackend(): Promise<Backend> {
  if (!instance) {
    instance = isTauri && !forceMock ? import('./tauri').then((m) => m.createTauriBackend()) : import('./mock').then((m) => m.createMockBackend());
  }
  return instance;
}
