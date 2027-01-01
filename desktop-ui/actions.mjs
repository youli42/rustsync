// Only registered actions can run. Values stay in the DOM and are read by
// their handler, never parsed as calls or looked up on the global object.
export const withId = fn => node => fn(node.dataset.id);
export const withEvent = fn => (node, event) => fn(node.dataset.id, event);
export const withRow = fn => (node, event) => fn(node.dataset.entryId ?? node.dataset.id, node.dataset.repoId, event);
export const withPolicy = fn => node => fn(node.dataset.id, node.dataset.policy);

export function bindActions(root, routes) {
  for (const [type, handlers] of Object.entries(routes)) {
    const attribute = type === 'click' ? 'data-action' : `data-${type}-action`;
    // Directory pickers dispatch non-bubbling input events after a selection.
    root.addEventListener(type, event => {
      let result;
      // The handler may replace the row or close a menu during dispatch.
      for (const node of event.composedPath()) {
        if (node === root) break;
        if (!node.hasAttribute) continue;
        if (type === 'click' && node.hasAttribute('data-stop-click')) event.stopPropagation();
        const name = node.getAttribute(attribute);
        if (name && Object.hasOwn(handlers, name)) {
          result = handlers[name](node, event);
          if (type === 'click' && node.hasAttribute('data-close-menu')) routes.click.closeContextMenu();
        }
        if (event.cancelBubble) break;
      }
      return result;
    }, type === 'input');
  }
}
