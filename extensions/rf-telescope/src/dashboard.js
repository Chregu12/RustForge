import { renderPulse } from "./pulse-panel.js";

const $ = (id) => document.getElementById(id);
const base = window.location.pathname.replace(/\/+$/, "");
const hasPulse = $("hours") !== null;
let page = 0;
let refreshId = 0;

async function read(path) {
    const response = await fetch(base + "/api/" + path, { cache: "no-store" });
    if (!response.ok) throw new Error("Request failed (" + response.status + ")");
    return response.json();
}

async function render() {
    const id = ++refreshId;
    const kind = $("kind").value;
    const query = new URLSearchParams({ page });
    if ($("tag").value) query.set("tag", $("tag").value);
    try {
        const [history, pulse] = await Promise.all([
            read(kind + "?" + query), hasPulse ? read("pulse?hours=" + $("hours").value) : null,
        ]);
        if (id !== refreshId) return;
        $("status").textContent = history.total + " entries";
        $("previous").disabled = page === 0;
        $("next").disabled = (page + 1) * history.per_page >= history.total;
        $("entries").replaceChildren(...history[kind].map((entry) => {
            const row = document.createElement("li");
            const button = document.createElement("button");
            button.textContent = entry.entry_type + " · " + new Date(entry.created_at).toLocaleString();
            button.addEventListener("click", async () => {
                try { $("detail").textContent = JSON.stringify(await read("entry/" + encodeURIComponent(entry.id)), null, 2); }
                catch (error) { $("status").textContent = error.message; }
            });
            row.append(button);
            return row;
        }));
        if (pulse) renderPulse(pulse);
    } catch (error) {
        if (id === refreshId) $("status").textContent = error.message;
    }
}

$("filters").addEventListener("submit", (event) => { event.preventDefault(); page = 0; $("detail").textContent = ""; render(); });
$("previous").addEventListener("click", () => { if (page) page--; render(); });
$("next").addEventListener("click", () => { page++; render(); });
$("hours")?.addEventListener("change", render);
$("refresh")?.addEventListener("click", render);
render();
