import { FileBox, Image as ImageIcon, Layers, LayoutGrid, List, RefreshCw, Scale, Sparkles, Upload, User, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Truncated } from '@/components/ui/truncated';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select';
import { Slider } from '@/components/ui/slider';
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group';
import { Breadcrumbs } from '@/features/library/Breadcrumbs';
import type { Crumb } from '@/lib/crumbs';
import { useUi } from '@/lib/store';
import type { SortKey } from '@/lib/types';

/** `sort` is the order the list on screen has (#130), which is not always the stored one: a
 * collection keeps its own, and "recently added" has a fixed one (`sortLocked`). */
export function Toolbar({ title, crumbs, count, onRescan, scanning, sort, onSort, sortLocked, onImport, onSaveSmart, collectionSort }: { title: string; crumbs?: Crumb[]; count: number; onRescan?: () => void; scanning?: boolean; sort: SortKey; onSort: (s: SortKey) => void; sortLocked?: boolean; onImport?: () => void; onSaveSmart?: () => void; collectionSort?: boolean }) {
  const { t } = useTranslation();
  const { tags, removeTag, text, setText, creator, setCreator, license, setLicense, material, setMaterial, fileType, setFileType, view, setView, tile, setTile } = useUi();
  const chips: Array<{ key: string; value: string | null; icon: React.ReactNode; clear: () => void; upper?: boolean }> = [
    { key: 'creator', value: creator, icon: <User className="size-3.5" />, clear: () => setCreator(null) },
    { key: 'license', value: license, icon: <Scale className="size-3.5" />, clear: () => setLicense(null) },
    { key: 'material', value: material, icon: <Layers className="size-3.5" />, clear: () => setMaterial(null) },
    { key: 'filetype', value: fileType, icon: <FileBox className="size-3.5" />, clear: () => setFileType(null), upper: true },
  ];
  return (
    <div className="flex flex-wrap items-center gap-2 px-5 pb-2 pt-3.5" data-testid="toolbar">
      {/* inside a folder the title is the last step of a trail whose earlier steps lead back up (#73) */}
      {crumbs?.length
        ? <Breadcrumbs crumbs={crumbs} className="gap-x-2 gap-y-0 text-sm" current={<Truncated as="h1" text={title} className="mr-1 max-w-[40ch] text-lg font-extrabold tracking-tight text-foreground" />} />
        : <Truncated as="h1" text={title} className="mr-1 max-w-[40ch] text-lg font-extrabold tracking-tight" />}
      <span className="text-sm font-semibold text-muted-foreground tabular" data-testid="result-count">{count}</span>
      {tags.map((tag) => (
        <span key={tag} className="inline-flex h-8 items-center gap-1.5 rounded-full bg-accent px-3 text-[13px] font-bold text-accent-foreground" data-testid="tag-chip">
          {tag}<button type="button" aria-label={t('common.removeNamed', { name: tag })} onClick={() => removeTag(tag)} data-testid="tag-chip-clear" className="rounded-full p-0.5 opacity-70 hover:bg-black/10 hover:opacity-100"><X className="size-3.5" /></button>
        </span>
      ))}
      {chips.filter((c) => c.value).map((c) => (
        <span key={c.key} className="inline-flex h-8 items-center gap-1.5 rounded-full bg-accent px-3 text-[13px] font-bold text-accent-foreground" data-testid={`${c.key}-chip`}>{c.icon}{c.upper ? c.value!.toUpperCase() : c.value}<button type="button" aria-label={t('common.removeNamed', { name: c.value })} onClick={c.clear} data-testid={`${c.key}-chip-clear`} className="rounded-full p-0.5 opacity-70 hover:bg-black/10 hover:opacity-100"><X className="size-3.5" /></button></span>
      ))}
      {text && (
        <span className="inline-flex h-8 items-center gap-1.5 rounded-full bg-accent px-3 text-[13px] font-bold text-accent-foreground">“{text}”<button type="button" aria-label={t('library.clearSearch')} onClick={() => setText('')} data-testid="search-chip-clear" className="rounded-full p-0.5 opacity-70 hover:bg-black/10 hover:opacity-100"><X className="size-3.5" /></button></span>
      )}
      <div className="ml-auto flex flex-wrap items-center justify-end gap-2">
        {onSaveSmart && <Button variant="outline" size="sm" onClick={onSaveSmart} data-testid="save-smart" title={t('collections.saveSmartHint')}><Sparkles />{t('collections.saveSmart')}</Button>}
        <Select value={sort} onValueChange={(v) => onSort(v as SortKey)} disabled={sortLocked}>
          <SelectTrigger size="sm" data-testid="sort" className="max-w-[220px]"><span className="hidden text-muted-foreground xl:inline">{t('library.sort')}</span><SelectValue /></SelectTrigger>
          <SelectContent>
            {collectionSort && <SelectItem value="collection" data-testid="sort-collection">{t('library.sortCollection')}</SelectItem>}
            <SelectItem value="modified" data-testid="sort-modified">{t('library.sortModified')}</SelectItem>
            <SelectItem value="added" data-testid="sort-added">{t('library.sortAdded')}</SelectItem>
            <SelectItem value="title" data-testid="sort-title">{t('library.sortTitle')}</SelectItem>
            <SelectItem value="creator" data-testid="sort-creator">{t('library.sortCreator')}</SelectItem>
            <SelectItem value="size" data-testid="sort-size">{t('library.sortSize')}</SelectItem>
          </SelectContent>
        </Select>
        <ToggleGroup type="single" value={view} onValueChange={(v) => v && setView(v as 'grid' | 'list')} aria-label={t('library.viewMode')}>
          <ToggleGroupItem value="grid" data-testid="view-grid"><LayoutGrid />{t('library.grid')}</ToggleGroupItem>
          <ToggleGroupItem value="list" data-testid="view-list"><List />{t('library.list')}</ToggleGroupItem>
        </ToggleGroup>
        {view === 'grid' && (
          <label className="flex items-center gap-2 text-muted-foreground" title={t('library.zoom')}>
            <ImageIcon className="size-4" />
            <Slider className="w-20" min={150} max={340} step={10} value={[tile]} onValueChange={([v]) => v && setTile(v)} aria-label={t('library.zoom')} />
          </label>
        )}
        {onRescan && <Button variant="outline" size="sm" onClick={onRescan} disabled={scanning} data-testid="rescan"><RefreshCw className={scanning ? 'animate-spin' : ''} />{t('library.rescan')}</Button>}
        {onImport && <Button size="sm" onClick={onImport} data-testid="import-open"><Upload />{t('import.open')}</Button>}
      </div>
    </div>
  );
}
