import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';

interface Props {
  /** The file to ask about; `null` keeps the dialog closed. */
  name: string | null;
  /** What happens besides the file going to the trash (the project keeps the rest, the inbox loses it). */
  body: string;
  pending: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}

/**
 * The question before one file goes to the OS trash. Every place that deletes a single file
 * asks through this dialog (spec rule 8): the files table of a project and the inbox.
 */
export function DeleteFileDialog({ name, body, pending, onConfirm, onCancel }: Props) {
  const { t } = useTranslation();
  return (
    <Dialog open={name !== null} onOpenChange={(o) => !o && onCancel()}>
      <DialogContent data-testid="delete-file-dialog">
        <DialogHeader><DialogTitle>{t('actions.deleteFileTitle', { name: name ?? '' })}</DialogTitle><DialogDescription>{body}</DialogDescription></DialogHeader>
        <DialogFooter>
          <Button variant="outline" onClick={onCancel} data-testid="delete-file-cancel">{t('common.cancel')}</Button>
          <Button variant="destructive" disabled={pending} onClick={onConfirm} data-testid="delete-file-confirm">{t('actions.moveToTrash')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
