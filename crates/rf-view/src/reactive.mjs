// Independently mounted keyed children keep their DOM and revision on parent updates.
function renderComponent(component, html) {
  const template = document.createElement("template");
  template.innerHTML = html;
  const selector = "[data-rf-component][data-rf-key]";
  const direct = (root) => [...root.querySelectorAll(selector)].filter((node) => {
    const ancestor = node.parentElement?.closest("[data-rf-component]");
    return !ancestor || ancestor === root;
  });
  const identity = (node) => JSON.stringify([node.dataset.rfComponent, node.dataset.rfKey]);
  const current = new Map();
  for (const node of direct(component)) {
    const key = identity(node);
    current.set(key, current.has(key) ? null : node);
  }
  const replacements = direct(template.content);
  const counts = new Map();
  for (const node of replacements) {
    const key = identity(node);
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  for (const node of replacements) {
    const key = identity(node);
    const existing = current.get(key);
    if (existing && counts.get(key) === 1) node.replaceWith(existing);
  }
  component.replaceChildren(template.content);
}

const publicFields = (component) => component.dataset.rfQueryFields?.split(" ") ?? [];
const fetchOptions = { credentials: "same-origin", mode: "same-origin", redirect: "error", cache: "no-store" };
const projections = new WeakMap();
const awaitingHistory = new WeakSet();

function componentUrl(component) {
  const url = new URL(component.dataset.rfComponent, location.href);
  if (url.origin !== location.origin) throw Error("Invalid component origin");
  return url;
}

function applyUpdate(component, update) {
  if (typeof update.html !== "string" || !Number.isSafeInteger(update.revision)) throw Error("Invalid component response");
  renderComponent(component, update.html);
  component.dataset.rfRevision = String(update.revision);
}

async function hydrate(component) {
  const fields = publicFields(component);
  if (!component.isConnected || !fields.length) return;
  if (component.getAttribute("aria-busy") === "true") {
    awaitingHistory.add(component);
    return;
  }
  projections.get(component)?.abort();
  const request = new AbortController();
  projections.set(component, request);
  try {
    const url = componentUrl(component);
    const page = new URLSearchParams(location.search);
    for (const name of fields) {
      const [value] = page.getAll(name);
      if (value !== undefined && new TextEncoder().encode(value).length <= 256) {
        url.searchParams.set(name, value);
      }
    }
    const response = await fetch(url, {
      ...fetchOptions,
      headers: { Accept: "application/json", "X-RF-Query": "1" },
      signal: request.signal,
    });
    if (!response.ok) throw Error("Hydration failed");
    const update = await response.json();
    if (!request.signal.aborted && component.isConnected) applyUpdate(component, update);
  } catch {
    if (!request.signal.aborted && component.isConnected) {
      component.dispatchEvent(new CustomEvent("rf:error", { bubbles: true }));
    }
  } finally {
    if (projections.get(component) === request) projections.delete(component);
  }
}

function hydratePage() {
  return Promise.all([...document.querySelectorAll("[data-rf-component][data-rf-query-fields]")].map(hydrate));
}

function syncQuery(component, mode) {
  if (mode !== "push" && mode !== "replace") return;
  const url = new URL(location.href);
  const fields = publicFields(component);
  for (const field of component.querySelectorAll("[data-rf-query]")) {
    if (field.closest("[data-rf-component]") !== component) continue;
    const name = field.dataset.rfQuery;
    if (!name || (fields.length && !fields.includes(name)) || typeof field.value !== "string" || field.type === "password") continue;
    if (field.value === "") url.searchParams.delete(name);
    else url.searchParams.set(name, field.value);
  }
  if (url.href !== location.href) {
    if (mode === "push") history.pushState(history.state, "", url);
    else history.replaceState(history.state, "", url);
  }
}

window.addEventListener("popstate", () => {
  const search = location.search;
  document.dispatchEvent(new CustomEvent("rf:history", { detail: { search } }));
  void hydratePage();
});

if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", hydratePage, { once: true });
} else {
  void hydratePage();
}

// Delegate submit handling so newly rendered component DOM can submit actions.
document.addEventListener("submit", async (event) => {
  const form = event.target;
  if (!(form instanceof HTMLFormElement) || !form.matches("[data-rf-action]")) return;
  const component = form.closest("[data-rf-component]");
  if (!component) return;
  event.preventDefault();
  if (component.getAttribute("aria-busy") === "true") return;

  projections.get(component)?.abort();
  component.setAttribute("aria-busy", "true");
  try {
    const historyMode = form.dataset.rfHistory;
    const data = new FormData(form, event.submitter);
    const token = data.get("_token");
    data.delete("_token");
    if ([...data.values()].some((value) => typeof value !== "string")) throw Error("Unsupported action input");
    const url = componentUrl(component);
    const headers = new Headers({ "Content-Type": "application/json", Accept: "application/json" });
    if (token) headers.set("X-CSRF-Token", token);
    let response = await fetch(url, {
      ...fetchOptions, method: "POST", headers, body: JSON.stringify({
        revision: Number(component.dataset.rfRevision),
        action: { type: form.dataset.rfAction, fields: Object.fromEntries(data) },
      }),
    });
    const conflicted = response.status === 409;
    const denied = response.status === 403;
    if (conflicted || denied) response = await fetch(url, fetchOptions);
    if (response.status === 422 && response.headers.get("content-type")?.includes("application/json")) {
      const { errors } = await response.json();
      if (errors && typeof errors === "object" && !Array.isArray(errors)) {
        component.dispatchEvent(new CustomEvent("rf:invalid", { bubbles: true, detail: { errors } }));
      }
    }
    if (!response.ok) throw Error("Component action failed");
    const update = await response.json();
    applyUpdate(component, update);
    if (!conflicted && !denied && !awaitingHistory.has(component)) syncQuery(component, historyMode);
    if (conflicted) component.dispatchEvent(new CustomEvent("rf:conflict", { bubbles: true }));
    if (denied) component.dispatchEvent(new CustomEvent("rf:error", { bubbles: true }));
  } catch {
    component.dispatchEvent(new CustomEvent("rf:error", { bubbles: true }));
  } finally {
    component.removeAttribute("aria-busy");
    if (awaitingHistory.delete(component)) void hydrate(component);
  }
});
