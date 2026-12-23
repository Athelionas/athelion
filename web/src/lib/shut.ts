/**
 * Closes a dialog and tells its owner at once. The dialog's own `close`
 * event comes a moment later; until then the page would still take the
 * dialog for open and let a key pass that was pressed right after it.
 * The owner is told once, whichever comes first, and the page is brought
 * up to date before anything else happens, so that a dialog opened by
 * that key is a new one.
 */
import { flushSync } from 'svelte';

export function shutter(dialog: () => HTMLDialogElement | undefined, closed: () => void): () => void {
  let told = false;
  return () => {
    const element = dialog();
    if (element?.open) element.close();
    if (told) return;
    told = true;
    closed();
    flushSync();
  };
}
