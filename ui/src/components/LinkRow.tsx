import type { MouseEvent, ReactNode } from "react";

// Forward a plain left click anywhere on the row to its primary-cell
// <Link className="rowlink">. Everything else is left alone: modified clicks (they
// belong to the real link), clicks on the link itself or another control, and the
// mouse-up that ends a text selection, so cell text stays copyable.
function followRowLink(e: MouseEvent<HTMLTableRowElement>) {
  if (e.defaultPrevented || e.button !== 0) return;
  if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  if ((e.target as Element).closest("a, button, input, select, textarea, label")) return;
  const selection = window.getSelection();
  if (selection && !selection.isCollapsed) return;
  e.currentTarget.querySelector<HTMLAnchorElement>("a.rowlink")?.click();
}

/** A table row that follows the `rowlink` it contains when clicked. The link stays
 *  the row's only tab stop and its only semantics; the handler is a pointer
 *  convenience on top, so the row takes no role, tabIndex or key handler. */
export default function LinkRow({ children }: { children: ReactNode }) {
  return (
    // Keyboard and assistive tech use the <Link> inside, which does the same thing.
    <tr className="clickable" onClick={followRowLink}>
      {children}
    </tr>
  );
}
