import "/reactive.mjs";

const result = document.querySelector("#result");
const component = document.querySelector("[data-rf-component]");
const count = () => component.querySelector("#count").textContent;

function nextEvent(target, name) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(Error("Missing browser event " + name)), 3000);
    target.addEventListener(name, (event) => { clearTimeout(timer); resolve(event); }, {once: true});
  });
}

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 60; attempt++) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw Error("component state did not settle");
}

try {
  const child = component.querySelector("[data-rf-key=child]");
  const childCount = () => child.querySelector("output").textContent;
  await waitFor(() => count() === "9" && childCount() === "7");
  const query = { headers: { "X-RF-Query": "1" } };
  const forbidden = await (await fetch("/action?private=123&child_count=50", query)).json();
  if (!forbidden.html.includes('<output id="count">0</output>')) throw Error("Foreign query fields affected parent");
  for (const path of ["/action?count=3&count=9", "/action?count=" + "a".repeat(257)]) {
    if ((await fetch(path, query)).status !== 400) throw Error("Unbounded or ambiguous public query was accepted");
  }
  child.querySelector("button").click();
  await waitFor(() => childCount() === "2");
  component.querySelector("button").click();
  await waitFor(() => count() === "2");
  const stale = await fetch("/action", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-CSRF-Token": "fixture-token" },
    body: JSON.stringify({ revision: 0, action: { type: "add", fields: { amount: "10" } } }),
  });
  if (stale.status !== 409) throw Error("stale update was accepted");
  if (component.querySelector("[data-rf-key=child]") !== child || childCount() !== "2") {
    throw Error("parent action replaced the keyed child or its state");
  }
  let messages;
  component.addEventListener("rf:invalid", (event) => { messages = event.detail.errors; }, {once: true});
  const error = nextEvent(component, "rf:error");
  component.querySelector("[name=amount]").value = "bad";
  component.querySelector("button").click();
  await error;
  if (messages?.amount?.[0] !== "Use a valid amount") throw Error("field validation message missing");
  if (count() !== "2") throw Error("invalid action changed state");
  component.querySelector("[name=amount]").value = "3";
  component.querySelector("button").click();
  await waitFor(() => count() === "5");
  const other = new DOMParser().parseFromString(await (await fetch("/other")).text(), "text/html");
  if (other.querySelector("#count").textContent !== "0") throw Error("session state leaked");
  if (new URL(location.href).searchParams.get("count") !== "5") throw Error("URL state not updated");
  const back = nextEvent(document, "rf:history");
  history.back();
  const changed = await back;
  if (new URLSearchParams(changed.detail.search).get("count") !== "2") throw Error("history did not restore query");
  await waitFor(() => count() === "2" && childCount() === "2");
  history.back();
  await waitFor(() => count() === "9" && childCount() === "2");
  history.back();
  await waitFor(() => count() === "9" && childCount() === "7");
  history.forward();
  await waitFor(() => count() === "9" && childCount() === "2");
  const persisted = await (await fetch("/action")).json();
  const persistedChild = await (await fetch("/child-action")).json();
  if (persisted.revision !== 2 || !persisted.html.includes('<output id="count">5</output>') || persistedChild.revision !== 1) {
    throw Error("Initial or history hydration mutated protected state");
  }
  result.textContent = "passed";
} catch (error) {
  result.textContent = "failed: " + error.message;
}
