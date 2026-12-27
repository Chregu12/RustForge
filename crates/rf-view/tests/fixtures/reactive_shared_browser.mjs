import "/reactive.mjs";

const result = document.querySelector("#result");
const component = document.querySelector("[data-rf-component]");
const count = () => component.querySelector("#count").textContent;
const token = () => component.querySelector('[name="_token"]').value;
const headers = () => ({ "Content-Type": "application/json", "X-CSRF-Token": token() });
const action = (path, revision, amount) => fetch(path, {
  method: "POST",
  headers: headers(),
  body: JSON.stringify({ revision, action: { type: "add", fields: { amount } } }),
});

function ensure(condition, message) {
  if (!condition) throw Error(message);
}

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 100; attempt++) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw Error("component state did not settle");
}

try {
  component.querySelector("button").click();
  await waitFor(() => count() === "2");
  const answers = await Promise.all([action("/left-action", 1, "3"), action("/action", 1, "3")]);
  ensure(answers[0].headers.get("x-fixture-replica") === "left", "left request reached wrong replica");
  ensure(answers[1].headers.get("x-fixture-replica") === "right", "right request reached wrong replica");
  ensure(answers.map((answer) => answer.status).sort().join() === "200,409", "competing revision did not conflict");
  let conflicts = 0;
  component.addEventListener("rf:conflict", () => { conflicts++; });
  component.querySelector("button").click();
  await waitFor(() => count() === "5" && component.dataset.rfRevision === "2");
  ensure(conflicts === 1, "client did not report a stale revision conflict");
  const previousToken = token();
  const login = await fetch("/login", { method: "POST", headers: headers() });
  ensure(login.status === 204, "login did not renew state");
  const refreshed = await fetch("/left-action").then((response) => response.json());
  ensure(refreshed.revision === 3 && refreshed.html.includes(">5</output>"), "renewal lost saved state");
  let denied = 0;
  component.addEventListener("rf:error", () => { denied++; });
  component.querySelector("button").click();
  await waitFor(() => count() === "5" && component.dataset.rfRevision === "3");
  ensure(denied === 1 && token() !== previousToken, "old CSRF token was accepted or not refreshed");
  component.querySelector("button").click();
  await waitFor(() => count() === "7" && component.dataset.rfRevision === "4");
  ensure(!document.cookie.includes("session="), "session cookie was readable from JavaScript");
  result.textContent = "passed";
} catch (error) {
  result.textContent = "failed: " + error.message;
}
