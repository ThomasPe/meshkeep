import { useEffect, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { toast } from 'sonner';
import type { AppInfo } from '@/lib/types';

const RESET_KEYS: Record<string, string> = { 'settings.json': 'settings', 'roots.json': 'roots', 'collections.json': 'collections' };

/**
 * Says once what the engine had to repair to start (#135): one of the app's own files that
 * could not be read and was set aside, or an index that was made again. These used to stop
 * the app from starting; now it starts from defaults, which the user has to hear about, or
 * empty favorites and missing folders look like a loss without a cause. The notes stay until
 * they are dismissed.
 */
export function useStartupNotices(info: AppInfo | undefined) {
  const { t } = useTranslation();
  const said = useRef(false);
  useEffect(() => {
    if (!info || said.current) return;
    said.current = true;
    for (const n of info.startupNotices ?? []) {
      if (n.kind === 'index_rebuilt') {
        toast.info(t('startup.indexRebuilt'), { description: t('startup.indexRebuiltHint'), duration: Infinity, closeButton: true });
        continue;
      }
      const key = RESET_KEYS[n.file];
      const kept = t('startup.reset.kept', { kept: n.kept, dir: info.dataDir });
      toast.warning(key ? t(`startup.reset.${key}`) : t('startup.reset.other', { file: n.file }), {
        description: key === 'roots' ? `${t('startup.reset.rootsHint')} ${kept}` : kept,
        duration: Infinity,
        closeButton: true,
      });
    }
  }, [info, t]);
}
