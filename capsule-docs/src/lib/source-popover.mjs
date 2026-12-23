/**
 * Opens a `:source` panel while the pointer rests on its button. The button
 * opens it without this script (src/lib/remark-source.mjs): by click, by tap
 * and by keyboard. A click on a panel the pointer opened keeps it open.
 */

const OPEN_AFTER = 200;
const CLOSE_AFTER = 250;

/** @param {Document} document */
export function watchSourceRefs(document) {
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    /** @type {HTMLElement | null} The panel the pointer opened. */
    let hovered = null;
    const buttonAt = (/** @type {any} */ target) =>
        target?.closest?.('button.source-ref');
    const panelOf = (/** @type {Element} */ button) =>
        document.getElementById(button.getAttribute('popovertarget') ?? '');
    const later = (/** @type {() => void} */ run, /** @type {number} */ ms) => {
        clearTimeout(timer);
        timer = setTimeout(run, ms);
    };
    document.addEventListener('pointerover', (event) => {
        if (event.pointerType !== 'mouse') return;
        const button = buttonAt(event.target);
        if (button) {
            const panel = panelOf(button);
            if (!panel || panel === hovered) return clearTimeout(timer);
            return later(() => {
                if (panel.matches(':popover-open')) return;
                panel.showPopover({ source: button });
                hovered = panel;
            }, OPEN_AFTER);
        }
        if (hovered?.contains(/** @type {Node} */ (event.target)))
            return clearTimeout(timer);
        later(() => {
            hovered?.hidePopover();
            hovered = null;
        }, CLOSE_AFTER);
    });
    document.addEventListener('click', (event) => {
        const button = buttonAt(event.target);
        clearTimeout(timer);
        if (!button || panelOf(button) !== hovered || !hovered) return;
        event.preventDefault();
        hovered = null;
    });
}
