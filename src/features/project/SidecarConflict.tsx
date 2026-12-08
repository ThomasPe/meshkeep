import { useQueryClient } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { reportError } from '@/lib/errors';
import { keys, useUpdateMetadata } from '@/lib/queries';
import { isAppError, type Project, type UpdateMetadata } from '@/lib/types';

/**
 * The question every save path asks when project.yaml changed on disk since it was read
 * (rule 2): take the file as it is now, or write over it. One dialog for the details form,
 * the inspector's tags and the hint chips (#129), which showed a toast before that told the
 * user to reload and offered nothing to do it with.
 *
 * `onClose` is closing without an answer (Esc, the X); what that means is the caller's.
 */
export function SidecarConflictDialog({ open, busy, onReload, onOverwrite, onClose }: { open: boolean; busy?: boolean; onReload: () => void; onOverwrite: () => void; onClose: () => void }) {
  const { t } = useTranslation();
  return (
    <Dialog open={open} onOpenChange={(o) => !o && onClose()}>
      <DialogContent data-testid="conflict-dialog">
        <DialogHeader><DialogTitle>{t('project.conflictTitle')}</DialogTitle><DialogDescription>{t('project.conflictBody')}</DialogDescription></DialogHeader>
        <DialogFooter>
          <Button variant="outline" disabled={busy} onClick={onReload} data-testid="conflict-reload">{t('project.reload')}</Button>
          <Button variant="destructive" disabled={busy} onClick={onOverwrite} data-testid="conflict-overwrite">{t('project.overwrite')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/**
 * A metadata save that is one action (a tag in the inspector, a hint that is applied), with
 * the conflict question attached: render `dialog` once and call `save`.
 *
 * A save that conflicts was rolled back to the stamp it was sent with, so the same save
 * would conflict again forever. "Reload" reads the project anew and drops the save; closing
 * the dialog does the same, since there is nothing typed to keep. "Overwrite" sends it again
 * with `force`.
 */
export function useSidecarSave() {
  const qc = useQueryClient();
  const update = useUpdateMetadata();
  const [conflict, setConflict] = useState<{ id: string; update: UpdateMetadata; onSuccess?: (p: Project) => void } | null>(null);
  const save = (id: string, upd: UpdateMetadata, onSuccess?: (p: Project) => void) => update.mutate({ id, update: upd }, {
    onSuccess,
    onError: (e) => { if (isAppError(e) && e.code === 'sidecar_conflict') setConflict({ id, update: upd, onSuccess }); else reportError(e); },
  });
  const reload = () => {
    if (conflict) void qc.invalidateQueries({ queryKey: keys.project(conflict.id) });
    setConflict(null);
  };
  const overwrite = () => {
    if (!conflict) return;
    const c = conflict;
    setConflict(null);
    update.mutate({ id: c.id, update: { ...c.update, force: true } }, { onSuccess: c.onSuccess, onError: reportError });
  };
  const dialog = <SidecarConflictDialog open={!!conflict} busy={update.isPending} onReload={reload} onOverwrite={overwrite} onClose={reload} />;
  return { save, dialog, isPending: update.isPending };
}
