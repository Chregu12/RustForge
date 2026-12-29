// Same-origin, validation-only requests for RustForge's Precognition middleware.

export class PrecognitionError extends Error {
  constructor(message, status = null) {
    super(message);
    this.name = "PrecognitionError";
    this.status = status;
  }
}

function fieldSelection(fields, required = false) {
  if (fields === undefined && !required) return [];
  if (!Array.isArray(fields) || fields.length === 0 || fields.length > 64) {
    throw new TypeError("Select between 1 and 64 validation fields");
  }
  if (fields.some((field) => typeof field !== "string" || !field || /[^\x21-\x7e]/.test(field)
      || field.includes(",") || (required && field.includes("*")))
      || new Set(fields).size !== fields.length || fields.join(",").length > 4096) {
    throw new TypeError("Invalid validation field selection");
  }
  return fields;
}

function encodeJson(data) {
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    throw new TypeError("JSON preview data must be an object");
  }
  try {
    const body = JSON.stringify(data, (_key, value) => {
      if (value instanceof Blob) throw new TypeError();
      return value;
    });
    if (body?.[0] !== "{") throw new TypeError();
    return body;
  } catch {
    throw new TypeError("JSON preview data must be serializable without files");
  }
}

const jsonPart = "_precognition_json";

function onlySelectedFiles(source, fields) {
  if (!(source instanceof FormData)) throw new TypeError("File preview requires FormData");
  const body = new FormData();
  for (const field of fields) {
    const entries = source.getAll(field);
    if (entries.length > 1 || (entries.length === 1 && !(entries[0] instanceof File))) {
      throw new TypeError("Each selected field must contain at most one file");
    }
    const file = entries[0];
    // FormData(form) uses an unnamed empty file for an untouched file input.
    if (file && (file.name || file.size)) body.append(field, file, file.name || "blob");
  }
  return body;
}

function mixedBody(data, files, jsonFields, fileFields) {
  const selectedFiles = fieldSelection(fileFields, true);
  const selectedJson = jsonFields === undefined ? [] : fieldSelection(jsonFields);
  const selection = fieldSelection([...selectedJson, ...selectedFiles]);
  if (selection.includes(jsonPart)) throw new TypeError("Reserved validation field");
  const body = onlySelectedFiles(files, selectedFiles);
  body.append(jsonPart, new Blob([encodeJson(data)], { type: "application/json" }), "fields.json");
  return { body, selection };
}

function uploadBody(source, jsonFields, fileFields) {
  if (!(source instanceof FormData)) throw new TypeError("Upload preview requires FormData");
  const selectedFiles = fileFields === undefined ? [] : fieldSelection(fileFields, true);
  const selectedJson = jsonFields === undefined ? [] : fieldSelection(jsonFields);
  const selection = selectedFiles.length || selectedJson.length
    ? fieldSelection([...selectedJson, ...selectedFiles]) : [];
  if (selection.includes(jsonPart)) throw new TypeError("Reserved validation field");
  const body = new FormData();
  const seen = new Set();
  for (const [name, value] of source) {
    if (typeof value === "string") {
      body.append(name, value);
      continue;
    }
    const normalized = name.replace(/\[([A-Za-z0-9_-]+)\]/g, ".$1");
    if (!selectedFiles.includes(normalized) || (!value.name && !value.size)) continue;
    if (seen.has(normalized)) throw new TypeError("Each selected field must contain at most one file");
    seen.add(normalized);
    body.append(name, value, value.name || "blob");
  }
  return { body, selection };
}

async function parsePreview(response) {
  if (response.headers.get("Precognition") !== "true") {
    throw new PrecognitionError("Server did not acknowledge the preview", response.status);
  }
  if (response.status === 204 && response.headers.get("Precognition-Success") === "true") {
    return { state: "valid" };
  }
  if (response.status !== 422) {
    throw new PrecognitionError("Unexpected preview response", response.status);
  }
  try {
    const { errors } = await response.json();
    if (!errors || typeof errors !== "object" || Array.isArray(errors)) throw new TypeError();
    const fields = Object.entries(errors);
    if (!fields.length || fields.some(([, messages]) => !Array.isArray(messages)
        || !messages.length || messages.some((message) => typeof message !== "string"))) {
      throw new TypeError();
    }
    return { state: "invalid", errors: Object.assign(Object.create(null), errors) };
  } catch {
    throw new PrecognitionError("Invalid preview validation response", 422);
  }
}

/**
 * Create a latest-response-only preview client for a same-origin write route.
 * The route must be protected by RustForge's Precognition middleware.
 */
export function createPreview(endpoint, {
  method = "POST", csrfToken, csrfHeader = "X-CSRF-Token", debounceMs = 0,
} = {}) {
  if (!Number.isInteger(debounceMs) || debounceMs < 0 || debounceMs > 2_147_483_647) {
    throw new TypeError("Preview debounce must fit the browser timer range");
  }
  let url;
  try {
    url = new URL(endpoint, globalThis.location.href);
  } catch {
    throw new TypeError("Invalid preview URL");
  }
  if (!["http:", "https:"].includes(url.protocol) || url.origin !== globalThis.location.origin
      || url.username || url.password) {
    throw new TypeError("Preview URL must use the current origin");
  }
  if (typeof method !== "string" || !["POST", "PUT", "PATCH", "DELETE"].includes(method.toUpperCase())) {
    throw new TypeError("Invalid preview method");
  }
  method = method.toUpperCase();
  const commonHeaders = new Headers({ Accept: "application/json", Precognition: "true" });
  if (csrfToken !== undefined) {
    if (typeof csrfToken !== "string" || !csrfToken
        || typeof csrfHeader !== "string"
        || !["x-csrf-token", "x-xsrf-token"].includes(csrfHeader.toLowerCase())) {
      throw new TypeError("Invalid preview CSRF configuration");
    }
    try {
      commonHeaders.set(csrfHeader, csrfToken);
    } catch {
      throw new TypeError("Invalid preview CSRF configuration");
    }
  }

  let active = null;
  function cancel() {
    active?.abort();
    active = null;
  }

  async function send(encode) {
    cancel();
    const current = new AbortController();
    active = current;
    try {
      const { body, selection, contentType } = encode();
      if (active !== current) return { state: "stale" };
      const headers = new Headers(commonHeaders);
      if (selection.length) headers.set("Precognition-Validate-Only", selection.join(","));
      if (contentType) headers.set("Content-Type", contentType);
      if (debounceMs > 0) {
        await new Promise((resolve) => {
          const finish = () => {
            clearTimeout(timer);
            current.signal.removeEventListener("abort", finish);
            resolve();
          };
          const timer = setTimeout(finish, debounceMs);
          current.signal.addEventListener("abort", finish, { once: true });
        });
        if (active !== current) return { state: "stale" };
      }
      let response;
      try {
        response = await fetch(url, {
          method, headers, body, signal: current.signal,
          mode: "same-origin", credentials: "same-origin", redirect: "error", cache: "no-store",
        });
      } catch {
        throw new PrecognitionError("Preview request failed");
      }
      if (active !== current) return { state: "stale" };
      const result = await parsePreview(response);
      return active === current ? result : { state: "stale" };
    } catch (error) {
      if (active !== current) return { state: "stale" };
      throw error;
    } finally {
      if (active === current) active = null;
    }
  }

  return {
    get validating() { return active !== null; },
    json: (data, fields) => send(() => ({
      body: encodeJson(data), selection: fieldSelection(fields), contentType: "application/json",
    })),
    form: (data, fields) => send(() => {
      if (!(data instanceof FormData) && !(data instanceof URLSearchParams)) {
        throw new TypeError("Form preview requires FormData or URLSearchParams");
      }
      const body = new URLSearchParams();
      for (const [name, value] of data) {
        if (typeof value !== "string") throw new TypeError("Form preview does not accept files");
        body.append(name, value);
      }
      return { body, selection: fieldSelection(fields) };
    }),
    files: (data, fields) => send(() => {
      const selection = fieldSelection(fields, true);
      return { body: onlySelectedFiles(data, selection), selection };
    }),
    uploads: (data, { jsonFields, fileFields } = {}) => send(() => uploadBody(data, jsonFields, fileFields)),
    mixed: (data, files, { jsonFields, fileFields } = {}) =>
      send(() => mixedBody(data, files, jsonFields, fileFields)),
    cancel,
  };
}
