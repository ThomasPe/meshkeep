// Hand-mirrored from crates/engine/src/model.rs and src-tauri/src/commands.rs.
// Keep field names identical to the Rust side (serde default, snake_case).

export type SyncMode = 'watch' | 'poll' | 'manual';
export type RootStatus = 'online' | 'offline' | 'unknown';
export type FileKind = 'model' | 'image' | 'document' | 'attachment' | 'other';
export type SortKey = 'modified' | 'title' | 'creator' | 'size' | 'added' | 'collection';
export type ThumbSource = 'render' | 'image' | 'embedded';

export interface LibraryRoot {
  id: string;
  path: string;
  mode: SyncMode;
  poll_interval_secs: number;
  added_at: string;
  last_scan_at: string | null;
  status: RootStatus;
  last_scan: ScanSummary | null;
  last_error: string | null;
  /** Which problem `last_error` is, where the window has its own words for it (engine `RootProblem`). */
  last_error_kind?: 'unreachable' | 'empty' | 'not_watched' | null;
}

export interface ScanSummary {
  projects: number;
  files: number;
  ignored: number;
  warnings: string[];
  warning_count: number;
  millis: number;
  trigger: string;
}

export interface FileEntry {
  rel_path: string;
  name: string;
  kind: FileKind;
  size: number;
  modified: string;
  slicer: string | null;
  embedded_thumbnail: boolean;
}

export type SidecarState = { state: 'missing' } | { state: 'ok' } | { state: 'malformed'; message: string };

export interface SidecarStamp {
  /** Nanoseconds as a decimal string: too large for a JavaScript number. */
  mtime_unix_nanos: string;
  size: number;
}

export interface Project {
  id: string;
  root_id: string;
  rel_path: string;
  title: string;
  creator: string | null;
  license: string | null;
  source_url: string | null;
  description: string | null;
  tags: string[];
  material: string | null;
  supports_required: boolean | null;
  /** `printing.notes` of the sidecar; read from the file by `get_project` and by a save, `null` in what the index hands out. */
  notes: string | null;
  thumbnail: string | null;
  files: FileEntry[];
  total_bytes: number;
  model_count: number;
  modified: string;
  sidecar: SidecarState;
  sidecar_stamp: SidecarStamp | null;
  warnings: string[];
  offline: boolean;
  favorite: boolean;
  added: string;
  thumb: string | null;
  slicer: string | null;
  /** Packed project (LIB-9): the zip (relative to the project folder) that holds the models; its entries are listed in `files` as `<archive>/<entry>`. */
  packed: string | null;
}

export interface ProjectSummary {
  id: string;
  root_id: string;
  rel_path: string;
  title: string;
  creator: string | null;
  tags: string[];
  thumbnail: string | null;
  file_count: number;
  model_count: number;
  total_bytes: number;
  modified: string;
  has_sidecar: boolean;
  offline: boolean;
  favorite: boolean;
  added: string;
  thumb: string | null;
  slicer: string | null;
  /** The packed archive when the project is packed (LIB-9). */
  packed: string | null;
}

/** Progress of packing or unpacking one project (LIB-9). */
export interface PackProgress { project_id: string; phase: 'pack' | 'verify' | 'unpack'; index: number; total: number; name: string }
/** Outcome of packing or unpacking several projects; the byte counts cover the ones that worked. */
export interface PackReport { projects: Project[]; failed: Array<{ project_id: string; message: string }>; bytes_before: number; bytes_after: number; warnings: string[] }

export interface ListQuery {
  root_id?: string | null;
  path_prefix?: string | null;
  tags?: string[];
  text?: string | null;
  favorites?: boolean;
  collection_id?: string | null;
  creator?: string | null;
  license?: string | null;
  material?: string | null;
  /** Model file extension without the dot (`stl`, `3mf`, ...). */
  file_type?: string | null;
  sort?: SortKey;
  limit?: number | null;
  offset?: number | null;
}

export interface TagCount {
  tag: string;
  count: number;
}

export interface FacetCount {
  value: string;
  count: number;
}

export interface Facets {
  creators: FacetCount[];
  licenses: FacetCount[];
  materials: FacetCount[];
  file_types: FacetCount[];
}

export type ThumbLocation = 'app_data' | 'project';

export interface BatchUpdate {
  add_tags?: string[];
  remove_tags?: string[];
  creator?: string;
  license?: string;
}

export type HintSource = 'three_mf' | 'shortcut' | 'readme' | 'source_url' | 'file_names' | 'folder_name' | 'library' | 'known_creator' | 'model_page';
/** What a model's web page said, shaped like an AI suggestion (META-7 stage 2). */
export interface PageSuggestion { title: string | null; creator: string | null; license: string | null; description: string | null; tags: string[]; new_tags: string[]; /** The page's cover picture, when it names one the app may download. */ image: string | null; url: string; site: string; cached: boolean }
export interface EnrichReport { fetched: number; cached: number; no_link: number; failed: Array<{ project_id: string; message: string }> }
export interface EnrichProgress { done: number; total: number }
export interface Hint { value: string; source: HintSource; confidence: number }
export interface Hints { creator: Hint[]; license: Hint[]; source_url: Hint[] }
export interface SuggestedProject extends ProjectSummary { source: HintSource; confidence: number }
export interface CreatorSuggestion { creator: string; confidence: number; projects: SuggestedProject[] }
export interface CreatorSuggestions { groups: CreatorSuggestion[]; without_hint: number; dismissed: number }

export interface HashProgress { done: number; total: number }
export type DuplicateKind = 'identical' | 'overlap';
export interface DuplicateMember extends ProjectSummary { shared_files: number; model_files: number; covers: string[]; shared?: Array<{ rel_path: string; also_in: string[] }> }
export interface DuplicateGroup { kind: DuplicateKind; files: number; bytes: number; members: DuplicateMember[] }
export interface DuplicateReport { groups: DuplicateGroup[]; candidates: number; hashed: number }
export interface MoveReport { moved: Project[]; failed: Array<{ project_id: string; message: string }> }
export interface PromoteItem { file: string; name: string }
export interface PromoteReport { created: Project[]; failed: Array<{ file: string; message: string }> }

export interface BatchReport {
  updated: number;
  failed: Array<{ project_id: string; message: string }>;
}

export interface FolderNode {
  name: string;
  rel_path: string;
  project_count: number;
  /** The folder is a project itself, not only a container of projects. */
  is_project: boolean;
  children: FolderNode[];
}

export interface ScanReport {
  root_id: string;
  projects: number;
  files: number;
  ignored: number;
  warnings: string[];
  millis: number;
}

export interface ScanProgress {
  root_id: string;
  projects_found: number;
}

export interface UpdateMetadata {
  title?: string;
  creator?: string;
  license?: string;
  source_url?: string;
  description?: string;
  tags?: string[];
  recommended_material?: string;
  supports_required?: boolean;
  notes?: string;
  expected_stamp?: SidecarStamp | null;
  force?: boolean;
}

export interface AppInfo {
  version: string;
  dataDir: string;
  testMode: boolean;
  e2eBuild: boolean;
  updater: boolean;
  store: boolean;
  channel: string | null;
  os: string;
  arch: string;
  webview: string;
  osVersion: string;
  /** What the engine had to repair to start (#135); empty on a normal start. */
  startupNotices: StartupNotice[];
}

/** A store file that could not be read (set aside as `kept`, defaults apply), or an index made again. */
export type StartupNotice = { kind: 'store_reset'; file: string; kept: string } | { kind: 'index_rebuilt' };

/** What `export_diagnostics` wrote (APP-8). */
export interface DiagnosticsReport {
  path: string;
  entries: string[];
  bytes: number;
}

export interface LibraryStats {
  projects: number;
  totalBytes: number;
  favorites: number;
}

export interface Collection {
  id: string;
  name: string;
  projects: string[];
}

export interface SmartCollection {
  id: string;
  name: string;
  query: ListQuery;
}

export type SourceKind = 'archive' | 'folder' | 'file';
/** `packed` (zip archives only, LIB-9): the archive goes into the project unextracted. */
export type ImportAction = 'project' | 'packed' | 'inbox' | 'skip';
export type ArchivePolicy = 'keep' | 'originals' | 'trash' | 'leave';

export interface ImportItem {
  source: string;
  kind: SourceKind;
  name: string;
  action: ImportAction;
  model_count: number;
  file_count: number;
  total_bytes: number;
  strip_prefix: string | null;
  warnings: string[];
  /** Creator, license and link guessed from names and small text files (shown in staging). */
  hints: ItemHints;
}

export interface ItemHints { creator: string | null; license: string | null; source_url: string | null }

export interface ImportRequest {
  root_id: string;
  items: Array<{ source: string; action: ImportAction; name: string }>;
  archive_policy: ArchivePolicy;
  /** Write hints from the extracted files into the new project.yaml files. */
  apply_hints?: boolean;
  /** Also read each new project's model page (needs the network setting). */
  fetch_pages?: boolean;
}

export interface ImportReport {
  root_id: string;
  projects: string[];
  /** The ones among them that were created packed (LIB-9). */
  packed?: string[];
  inbox_files: number;
  skipped: number;
  errors: string[];
  metadata_written: number;
  pages_read: number;
  warnings: string[];
}

export interface ImportProgress {
  index: number;
  total: number;
  name: string;
  phase: 'copy' | 'metadata';
}

export interface InboxFile {
  name: string;
  kind: FileKind;
  size: number;
  modified: string;
}

export interface ThumbJob {
  project_id: string;
  rel_path: string;
  source: ThumbSource;
  /** Size and time of the source file when the job was handed out; the result goes back with them (#124). */
  size: number;
  modified: string;
}

export interface UpdateInfo {
  available: boolean;
  version: string | null;
  notes: string | null;
  date: string | null;
}

/** The cached preview of one model file of a project (VIEW-8); files without an entry are not rendered yet. */
export interface FileThumb {
  rel_path: string;
  key: string | null;
  /** Rendering failed for the file as it is now; not tried again until it changes. */
  failed: boolean;
}

export interface ThumbStats {
  pending: number;
  done: number;
  failed: number;
}

export interface AppError {
  code: 'sidecar_conflict' | 'sidecar_invalid' | 'root_offline' | 'not_found' | 'root_exists' | 'not_a_directory' | 'invalid_pattern' | 'invalid_name' | 'already_exists' | 'not_allowed' | 'io' | 'index' | 'serde' | 'watch' | 'shell' | 'updater' | 'mock' | 'ai_disabled' | 'ai_unauthorized' | 'ai_rate_limited' | 'ai_invalid_response' | 'ai_unavailable' | 'keyring' | 'page_fetch_disabled' | 'page_fetch' | 'conventions_invalid';
  message: string;
}

// ---- AI assistance (ADR-0003); mirrors crates/engine/src/ai.rs ------------------------------

/** The services the engine has a client for; each one has its own endpoint, default model and key. */
export type AiProviderKind = 'anthropic' | 'openai' | 'gemini';
export const AI_PROVIDERS: AiProviderKind[] = ['anthropic', 'openai', 'gemini'];

/** The `ai` block of settings.json: endpoint and model, never the key. */
/** Opt-in network features (META-7 stage 2); each one is listed in the privacy policy. */
export interface NetworkSettings { fetch_model_pages: boolean }

/** The local MCP server for AI agents (ADR-0004). */
export interface McpSettings { enabled: boolean; port: number; token: string; allow_writes: boolean; allow_deletes: boolean; import_dirs: string[]; allow_ai: boolean }
/** One writing tool call an agent made over MCP, as the journal recorded it (#103). `projects` holds at most 50 of `project_count`. */
export interface McpAuditProject { id: string; title: string }
export interface McpAuditEntry { at: string; tool: string; projects: McpAuditProject[]; project_count: number; args: Record<string, unknown>; failed: number }
/** A page of that journal, newest first. */
export interface McpAuditPage { entries: McpAuditEntry[]; total: number }
/** Library conventions per root (#58): the file as text plus what it parses to. */
export interface ConventionsView { root_id: string; path: string; text: string | null; parsed: Record<string, unknown> | null; error: string | null }
export interface ConventionDeviation { project_id: string; rel_path: string; kind: 'folder' | 'title' | 'license' | 'tags'; current: string; expected: string; fixable: boolean }
export interface ConventionReport { root_id: string; checked: number; deviations: ConventionDeviation[] }
export interface McpStatus { running: boolean; port: number; error: string | null; requests: number; rejected: number; lastRequestAt: string | null; exePath: string; downloadsDir: string | null }

export interface AiSettings {
  provider: AiProviderKind;
  /** `null` means the provider's own endpoint. */
  base_url: string | null;
  /** Saved empty, it becomes the provider's default model. */
  model: string;
}

/** `AiSettings` plus whether a key is stored for its provider; the key itself never comes back over IPC. */
export interface AiSettingsView extends AiSettings {
  hasKey: boolean;
  /** The provider's own endpoint, used when `base_url` is null. */
  defaultBaseUrl: string;
}

export interface AiTestReport {
  model: string;
}

/** What left the machine for a suggestion, shown in the dialog. */
export interface AiSent {
  thumbnail: boolean;
  files: number;
  documents: string[];
  sidecar: boolean;
  /** How many of the library's tags went along as the vocabulary to choose from. */
  vocabulary: number;
}

export interface MetadataSuggestion {
  title: string | null;
  creator: string | null;
  license: string | null;
  description: string | null;
  tags: string[];
  /** Tags no project in the library carries yet. */
  new_tags: string[];
  model: string;
  cached: boolean;
  sent: AiSent;
}

export function isAppError(e: unknown): e is AppError {
  return typeof e === 'object' && e !== null && 'code' in e && 'message' in e;
}

export type LibraryChanged = { rootId: string | null; report: ScanReport | null; reason: 'scan' | 'watch' | 'poll' | 'startup' | 'resync' | 'catchup' | 'root_removed' | 'rename' | 'delete' | 'thumbs_cleared' | 'import' | 'move' | 'pack'; error?: string; oldId?: string; newId?: string; oldIds?: string[] };

/** A photo stored inside one of the project's 3MF files (MakerWorld downloads). */
export interface EmbeddedPicture {
  /** The 3MF, relative to the project directory. */
  file: string;
  /** Zip entry name inside it. */
  entry: string;
  name: string;
  size: number;
}
