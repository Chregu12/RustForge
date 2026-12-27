import { createPreview, PrecognitionError } from "/precognition.mjs";

const csrfToken = "fixture-csrf";
const options = { csrfToken };
const good = { account: { email: "preview@example.test" } };
const bad = { account: { email: "no-email" } };
const browserFetch = globalThis.fetch.bind(globalThis);

function check(predicate, label) {
  if (!predicate) throw new Error(label);
}

async function rejects(operation, expected, label) {
  let error;
  try {
    await operation();
  } catch (failure) {
    error = failure;
  }
  check(expected(error), label);
}

async function run() {
  const json = createPreview("/json", options);
  check((await json.json(good, ["account.email"])).state === "valid", "JSON preview");
  const invalid = await json.json(bad);
  check(invalid.state === "invalid" && invalid.errors["account.email"].length === 1,
    "JSON field errors");

  const typed = createPreview("/typed-form", options);
  const invitation = new FormData();
  invitation.set("account[email]", "invite@example.test");
  check((await typed.form(invitation, ["account.email"])).state === "valid", "typed URL-encoded preview");
  const invalidTypedForm = await typed.form(new URLSearchParams({ "account[email]": "invalid" }));
  check(invalidTypedForm.state === "invalid" && invalidTypedForm.errors["account.email"].length === 1,
    "typed form preview preserves nested errors");
  invitation.set("account[email]", "denied@example.test");
  await rejects(() => typed.form(invitation), (error) => error instanceof PrecognitionError && error.status === 403,
    "typed form runs authorization");
  invitation.set("account[email]", new File(["no upload"], "private.txt"));
  await rejects(() => typed.form(invitation), (error) => error instanceof TypeError, "urlencoded preview omits files");

  const files = createPreview("/files", { csrfToken, csrfHeader: "X-XSRF-TOKEN" });
  const form = new FormData();
  form.set("avatar", new File(["preview avatar"], "avatar.txt"));
  form.set("do_not_copy", new File(["private-unselected-fixture"], "private.txt"));
  form.set("notes", "private-unselected-fixture");
  check((await files.files(form, ["avatar"])).state === "valid", "selected multipart preview");
  form.set("avatar", new File(["wrong"], "avatar.txt"));
  const failed = await files.files(form, ["avatar"]);
  check(failed.state === "invalid" && failed.errors.avatar[0] === "Invalid fixture file",
    "multipart field errors");
  form.set("avatar", new File([], ""));
  const missing = await files.files(form, ["avatar"]);
  check(missing.state === "invalid" && missing.errors.avatar[0] === "Choose a file",
    "empty file input is treated as missing");
  await rejects(() => files.files(form, ["avatar", "avatar"]), (error) => error instanceof TypeError,
    "duplicate selection rejected locally");

  const mixed = createPreview("/mixed", options);
  const combined = { jsonFields: ["account.email"], fileFields: ["avatar"] };
  form.set("avatar", new File(["preview avatar"], "avatar.txt"));
  check((await mixed.mixed(good, form, combined)).state === "valid", "mixed JSON and file preview");
  form.set("avatar", new File(["wrong"], "avatar.txt"));
  const both = await mixed.mixed(bad, form, combined);
  check(both.state === "invalid" && both.errors["account.email"].length === 1
    && both.errors.avatar[0] === "Invalid fixture file", "combined field errors");
  const onlyJson = await mixed.json(good, ["account.email"]);
  check(onlyJson.state === "valid", "same route skips files in JSON-only mode");
  form.delete("avatar");
  const omitted = await mixed.mixed(good, form, combined);
  check(omitted.state === "invalid" && omitted.errors.avatar[0] === "Choose a file",
    "missing file reported alongside valid JSON");
  await rejects(() => mixed.mixed(good, form, {
    jsonFields: ["avatar"], fileFields: ["avatar"],
  }), (error) => error instanceof TypeError, "overlapping selections rejected locally");


  const native = new FormData();
  native.set("account[email]", "invalid");
  native.set("avatar", new File(["wrong"], "avatar.txt"));
  const nativePreview = () => browserFetch("/form-data", {
    method: "POST",
    headers: { Precognition: "true", "X-CSRF-Token": csrfToken },
    body: native,
  });
  const invalidForm = await nativePreview();
  const nativeErrors = (await invalidForm.json()).errors;
  check(invalidForm.status === 422 && nativeErrors["account.email"] && nativeErrors.avatar,
    "native FormData returns nested text and file errors");
  native.set("account[email]", good.account.email);
  native.set("avatar", new File(["preview avatar"], "avatar.txt"));
  check((await nativePreview()).status === 204, "native FormData validates all fields");
  native.set("account", "conflict");
  check((await nativePreview()).status === 400, "ambiguous native FormData rejected");

  const typedUpload = createPreview("/typed-upload", options);
  const upload = new FormData();
  upload.set("account[email]", good.account.email);
  upload.set("avatar", new File([await (await browserFetch("/fixture.png")).blob()], "avatar.png"));
  upload.set("ignored", new File(["private-unselected-fixture"], "unselected.png"));
  const uploadFields = { jsonFields: ["account.email"], fileFields: ["avatar"] };
  check((await typedUpload.uploads(upload, uploadFields)).state === "valid", "typed browser image upload");
  upload.set("avatar", new File(["text"], "avatar.png", { type: "image/png" }));
  const invalidTypedUpload = await typedUpload.uploads(upload, uploadFields);
  check(invalidTypedUpload.state === "invalid" && invalidTypedUpload.errors.avatar.length === 1, "typed upload inspects bytes");
  const unselectedUpload = await typedUpload.uploads(upload, { jsonFields: ["account.email"] });
  check(unselectedUpload.state === "valid", "text-only typed upload preview excludes photos");

  for (const [path, status, config] of [
    ["/missing-marker", 204, options], ["/missing-success", 204, options],
    ["/bad-errors", 422, options], ["/json", 403, {}], ["/redirect", null, options],
  ]) {
    await rejects(() => createPreview(path, config).json(good),
      (error) => error instanceof PrecognitionError && error.status === status,
      "non-preview response must fail");
  }
  await rejects(() => createPreview("http://127.0.0.1:1/write", options),
    (error) => error instanceof TypeError, "cross-origin URL rejected before request");

  let sent = 0;
  globalThis.fetch = (url, init) => {
    if (url.pathname === "/json") sent++;
    return browserFetch(url, init);
  };
  try {
    const preview = createPreview("/json", { ...options, debounceMs: 100 });
    const older = preview.json({ account: { email: "old" } });
    const latest = preview.json(good);
    check(preview.validating && sent === 0, "pending preview is debounced");
    check((await older).state === "stale", "superseded preview canceled before dispatch");
    check((await latest).state === "valid" && sent === 1 && !preview.validating,
      "only newest debounced request reached the server");
    const canceled = preview.json(good);
    preview.cancel();
    check((await canceled).state === "stale" && sent === 1 && !preview.validating,
      "manual cancellation clears pending work");
  } finally {
    globalThis.fetch = browserFetch;
  }

  // Let the older HTTP response arrive even after the client calls abort.
  // This exercises the independent latest-response check, not just Fetch abort().
  let oldSignal;
  globalThis.fetch = (url, init) => {
    if (url.pathname === "/race") {
      const { signal, ...withoutAbort } = init;
      if (init.body.includes('"slow"')) oldSignal = signal;
      return browserFetch(url, withoutAbort);
    }
    return browserFetch(url, init);
  };
  try {
    const race = createPreview("/race", options);
    const old = race.json({ account: { email: "slow" } });
    await browserFetch("/race-started");
    check((await race.json(good)).state === "valid", "newest request won");
    check(oldSignal?.aborted, "older request was aborted");
    await browserFetch("/release-race");
    check((await old).state === "stale", "older HTTP response discarded");
  } finally {
    globalThis.fetch = browserFetch;
  }
}

const output = document.getElementById("result");
try {
  await run();
  output.textContent = "passed";
} catch (error) {
  output.textContent = "failed: " + error.message;
}
