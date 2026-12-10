import { Check, CloudOff, CloudUpload, ExternalLink, Info, Loader2 } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select';
import { Switch } from '@/components/ui/switch';
import { Textarea } from '@/components/ui/textarea';
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip';
import { TagEditor } from '@/features/library/TagEditor';
import { SidecarConflictDialog } from '@/features/project/SidecarConflict';
import { reportError } from '@/lib/errors';
import { useUpdateMetadata } from '@/lib/queries';
import { isAppError, type Project, type UpdateMetadata } from '@/lib/types';

const LICENSES = ['CC-BY-4.0', 'CC-BY-SA-4.0', 'CC-BY-NC-4.0', 'CC-BY-NC-SA-4.0', 'CC0-1.0', 'MIT', 'GPL-3.0', 'Personal use'];
const MATERIALS = ['PLA', 'PLA Silk', 'PETG', 'ABS', 'ASA', 'TPU', 'Resin'];
const NONE = '__none__';
/** After a save failed: how long the form waits before it sends the same state again, once per entry. */
const RETRY_AFTER_MS = [2000, 4000];

export function MetadataForm({ project: p, onReload }: { project: Project; onReload: () => void }) {
  const { t } = useTranslation();
  const update = useUpdateMetadata();
  const [form, setForm] = useState(() => toForm(p));
  // A save that met a changed project.yaml waits here for the user's answer, and nothing is
  // saved until it is given: closing the dialog (Esc, the X) only puts it away. It used to
  // end the wait, and auto-save ran into the same conflict a second later, again and again
  // (#129). The status line then says what is open and brings the dialog back.
  const [conflict, setConflict] = useState(false);
  const [asking, setAsking] = useState(false);
  const [savedAt, setSavedAt] = useState<number | null>(null);
  // The form snapshot of a save that failed for another reason than a conflict (a project.yaml
  // that does not parse, a file another program holds), and how often it was tried. The same
  // state is tried again a few times, further apart each time (`RETRY_AFTER_MS`): a file that
  // was held for a moment is written then. After that it rests until the user edits or asks,
  // instead of a try and an error every second.
  const [failed, setFailed] = useState<{ snapshot: string; tries: number } | null>(null);
  // the form snapshot of the save in flight: edits made meanwhile survive the refetch
  const sent = useRef<string | null>(null);
  const formRef = useRef(form);
  formRef.current = form;
  // what the form was last filled from: tells a value the user typed from one the file gave
  const based = useRef({ id: p.id, form: toForm(p) });
  useEffect(() => {
    const next = toForm(p);
    const from = based.current;
    based.current = { id: p.id, form: next };
    // the answer to the save of exactly this form state, or another project: the file's values
    if (p.id !== from.id || (sent.current !== null && JSON.stringify(formRef.current) === sent.current)) { setForm(next); sent.current = null; }
    // The file changed with no save under way (another program wrote it, a new preview picture
    // was picked) while the form may hold edits auto-save has not sent yet: those stay, and
    // the fields the user did not touch follow the file. A form without edits becomes `next`.
    else if (sent.current === null) setForm((f) => merge(from.form, f, next));
    setFailed(null); // the file changed: what failed before may work now
    // An open conflict stays open when the file is read again (the watcher does that a moment
    // after the other program wrote): the question is the user's to answer (rule 2). Ending it
    // here let auto-save go on with the new stamp and write the user's value over the other
    // program's in the same field. Another project is another matter.
    if (p.id !== from.id) { setConflict(false); setAsking(false); }
  }, [p.id, p.sidecar_stamp?.mtime_unix_nanos, p.sidecar_stamp?.size]); // eslint-disable-line react-hooks/exhaustive-deps
  // "reload" after a conflict drops the local edits right away: if the refetch brings the same
  // stamp back, a still-dirty form would auto-save again and show the dialog in a loop
  const reload = () => { setConflict(false); setAsking(false); sent.current = null; based.current = { id: p.id, form: toForm(p) }; setForm(toForm(p)); onReload(); };

  const set = <K extends keyof typeof form>(k: K, v: (typeof form)[K]) => setForm((f) => ({ ...f, [k]: v }));
  const dirty = JSON.stringify(form) !== JSON.stringify(toForm(p));
  // Nothing left to decide: the file says what the form says. Measured against the file as it
  // was last read (`based`), not against `p`: for the length of a save `p` holds the values the
  // save hopes for, and the render that opens the conflict can still see them (the cache takes
  // them back a timer later). Against `p` that render found nothing to save and closed the
  // question it had just opened, and the dialog never showed.
  const formText = JSON.stringify(form);
  useEffect(() => {
    if (conflict && formText === JSON.stringify(based.current.form)) { setConflict(false); setAsking(false); }
  }, [conflict, formText, p.sidecar_stamp?.mtime_unix_nanos, p.sidecar_stamp?.size]);

  // `asked`: the user pressed "retry", so the error is shown even if it was shown before
  const save = (force = false, asked = false) => {
    const snapshot = JSON.stringify(form);
    const upd: UpdateMetadata = { ...changes(toForm(p), form), expected_stamp: p.sidecar_stamp ?? null, force };
    const triedBefore = failed?.snapshot === snapshot ? failed.tries : 0;
    sent.current = snapshot;
    update.mutate({ id: p.id, update: upd }, {
      onSuccess: () => { setConflict(false); setAsking(false); setFailed(null); setSavedAt(Date.now()); },
      onError: (e) => {
        sent.current = null;
        if (isAppError(e) && e.code === 'sidecar_conflict') { setConflict(true); setAsking(true); return; }
        setFailed({ snapshot, tries: triedBefore + 1 });
        // said once per state: a retry that fails the same way shows in the status line
        if (triedBefore === 0 || asked) reportError(e);
      },
    });
  };

  // Auto-save (META-2): a second after the last edit, or at once when focus leaves the form.
  // Nothing is written while a save runs or a conflict waits for the user's decision. A state
  // whose save failed is tried again after `RETRY_AFTER_MS`, then waits for an edit or "retry".
  const saveRef = useRef(save);
  saveRef.current = save;
  const blocked = update.isPending || conflict || p.offline;
  const failedTries = dirty && failed?.snapshot === JSON.stringify(form) ? failed.tries : 0;
  const wait = !dirty || blocked ? null : failedTries === 0 ? 1000 : RETRY_AFTER_MS[failedTries - 1] ?? null;
  useEffect(() => {
    if (wait === null) return;
    const timer = setTimeout(() => saveRef.current(), wait);
    return () => clearTimeout(timer);
  }, [form, wait, failedTries]);
  const onBlur = (e: React.FocusEvent<HTMLFormElement>) => {
    if (e.relatedTarget && e.currentTarget.contains(e.relatedTarget as Node)) return;
    if (dirty && !blocked && failedTries === 0) saveRef.current();
  };
  const status = update.isPending ? 'saving' : conflict ? 'conflict' : failedTries > RETRY_AFTER_MS.length ? 'failed' : failedTries > 0 ? 'retrying' : dirty ? 'pending' : savedAt ? 'saved' : 'idle';

  return (
    <form className="grid gap-4" onSubmit={(e) => { e.preventDefault(); if (dirty && !blocked) save(); }} onBlur={onBlur} data-testid="metadata-form">
      <div className="flex items-center gap-2.5">
        <h2 className="text-base font-extrabold tracking-tight">{t('project.metadata')}</h2>
        {p.sidecar.state === 'ok' ? <Badge variant="success"><Check />{t('inspector.sidecarOk')}</Badge> : p.sidecar.state === 'malformed' ? <Badge variant="warning" title={p.sidecar.message}>{t('inspector.sidecarMalformed')}</Badge> : <Badge variant="outline">{t('inspector.sidecarMissing')}</Badge>}
      </div>
      <Field label={t('project.title')}><Input value={form.title} onChange={(e) => set('title', e.target.value)} data-testid="field-title" /></Field>
      <Field label={t('project.creator')}><Input value={form.creator} onChange={(e) => set('creator', e.target.value)} data-testid="field-creator" /></Field>
      <Field label={t('project.license')}>
        <Select value={form.license} onValueChange={(v) => set('license', v)}>
          <SelectTrigger className="w-full rounded-[10px] shadow-none" data-testid="field-license"><SelectValue /></SelectTrigger>
          <SelectContent><SelectItem value={NONE}>{t('inspector.notSet')}</SelectItem>{LICENSES.concat(form.license && !LICENSES.includes(form.license) && form.license !== NONE ? [form.license] : []).map((l) => <SelectItem key={l} value={l}>{l}</SelectItem>)}</SelectContent>
        </Select>
      </Field>
      <Field label={t('project.sourceUrl')}>
        <div className="flex gap-1.5"><Input value={form.source_url} placeholder="https://…" onChange={(e) => set('source_url', e.target.value)} />{form.source_url && <Button asChild variant="outline" size="icon"><a href={form.source_url} target="_blank" rel="noreferrer"><ExternalLink /></a></Button>}</div>
      </Field>
      <Field label={t('inspector.tags')}><TagEditor tags={form.tags} onChange={(tags) => set('tags', tags)} className="py-1" /></Field>
      <Field label={t('project.description')}><Textarea rows={4} value={form.description} onChange={(e) => set('description', e.target.value)} data-testid="field-description" /></Field>
      <div className="grid grid-cols-2 gap-3">
        <Field label={t('project.material')}>
          <Select value={form.material} onValueChange={(v) => set('material', v)}>
            <SelectTrigger className="w-full rounded-[10px] shadow-none"><SelectValue /></SelectTrigger>
            <SelectContent><SelectItem value={NONE}>{t('project.any')}</SelectItem>{MATERIALS.concat(form.material && !MATERIALS.includes(form.material) && form.material !== NONE ? [form.material] : []).map((m) => <SelectItem key={m} value={m}>{m}</SelectItem>)}</SelectContent>
          </Select>
        </Field>
        <Field label={t('project.supportsRequired')}><div className="flex h-9 items-center"><Switch checked={form.supports} onCheckedChange={(v) => set('supports', v)} /></div></Field>
      </div>
      <Field label={t('project.notes')}><Input value={form.notes} placeholder={t('project.notesPlaceholder')} onChange={(e) => set('notes', e.target.value)} data-testid="field-notes" /></Field>
      <div className="flex items-center gap-3">
        <span className="inline-flex h-9 items-center gap-1.5 text-xs font-semibold text-muted-foreground" data-testid="autosave-status" data-state={status} aria-live="polite">
          {status === 'saving' ? <><Loader2 className="size-3.5 animate-spin" />{t('project.autosave.saving')}</> : status === 'pending' ? <><CloudUpload className="size-3.5" />{t('project.autosave.pending')}</> : status === 'retrying' ? <><CloudOff className="size-3.5 text-warning" />{t('project.autosave.retrying')}</> : status === 'failed' ? <><CloudOff className="size-3.5 text-warning" />{t('project.autosave.failed')}</> : status === 'conflict' ? <><CloudOff className="size-3.5 text-warning" />{t('project.autosave.conflict')}</> : status === 'saved' ? <><Check className="size-3.5 text-success" />{t('project.autosave.saved')}</> : <>{t('project.autosave.idle')}</>}
        </span>
        {status === 'conflict' && <Button type="button" size="sm" variant="outline" onClick={() => setAsking(true)} data-testid="autosave-resolve">{t('project.autosave.resolve')}</Button>}
        {(status === 'retrying' || status === 'failed') && <Button type="button" size="sm" variant="outline" disabled={blocked} onClick={() => save(false, true)} data-testid="autosave-retry">{t('common.retry')}</Button>}
        <Tooltip>
          <TooltipTrigger asChild><button type="button" aria-label={t('project.saveHint')} className="rounded-full p-1 text-muted-foreground hover:bg-secondary hover:text-foreground" data-testid="save-hint"><Info className="size-4" /></button></TooltipTrigger>
          <TooltipContent side="right" className="max-w-[40ch]">{t('project.saveHint')}</TooltipContent>
        </Tooltip>
      </div>

      <SidecarConflictDialog open={conflict && asking} busy={update.isPending} onReload={reload} onOverwrite={() => save(true)} onClose={() => setAsking(false)} />
    </form>
  );
}

function toForm(p: Project) {
  return { title: p.title, creator: p.creator ?? '', license: p.license ?? NONE, source_url: p.source_url ?? '', description: p.description ?? '', tags: p.tags, material: p.material ?? NONE, supports: p.supports_required ?? false, notes: p.notes ?? '' };
}

/**
 * The form after the file changed under it: every field the user changed since the form was
 * filled from `base` keeps what the user entered, the others take the file's new value.
 */
function merge(base: ReturnType<typeof toForm>, form: ReturnType<typeof toForm>, next: ReturnType<typeof toForm>): ReturnType<typeof toForm> {
  const out: Record<string, unknown> = { ...next };
  for (const k of Object.keys(next) as Array<keyof typeof next>) if (JSON.stringify(form[k]) !== JSON.stringify(base[k])) out[k] = form[k];
  return out as unknown as ReturnType<typeof toForm>;
}

/**
 * Only what the user changed. The form shows a value for every field, also for the ones the
 * sidecar does not set (a switch is off, a text is empty); sending them all wrote
 * `supports_required: false` into every project that was edited and cleared whatever the
 * form could not show (#114). A field that was not touched is not part of the save.
 */
function changes(base: ReturnType<typeof toForm>, form: ReturnType<typeof toForm>): UpdateMetadata {
  const u: UpdateMetadata = {};
  if (form.title !== base.title) u.title = form.title;
  if (form.creator !== base.creator) u.creator = form.creator;
  if (form.license !== base.license) u.license = form.license === NONE ? '' : form.license;
  if (form.source_url !== base.source_url) u.source_url = form.source_url;
  if (form.description !== base.description) u.description = form.description;
  if (JSON.stringify(form.tags) !== JSON.stringify(base.tags)) u.tags = form.tags;
  if (form.material !== base.material) u.recommended_material = form.material === NONE ? '' : form.material;
  if (form.supports !== base.supports) u.supports_required = form.supports;
  if (form.notes !== base.notes) u.notes = form.notes;
  return u;
}

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return <div className="grid gap-1.5"><Label>{label}</Label>{children}</div>;
}
