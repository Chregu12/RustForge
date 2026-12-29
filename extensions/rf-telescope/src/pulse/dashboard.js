import { renderPulse } from "./pulse-panel.js";

const base = window.location.pathname.replace(/\/+$/, "");
const hours = document.getElementById("hours");
let revision = 0;

async function refresh() {
    const request = ++revision;
    try {
        const response = await fetch(base + "/api/pulse?hours=" + encodeURIComponent(hours.value), {cache: "no-store"});
        if (!response.ok) throw new Error("Pulse metrics are unavailable (" + response.status + ")");
        const snapshot = await response.json();
        if (request === revision) renderPulse(snapshot);
    } catch (error) {
        if (request !== revision) return;
        const status = document.getElementById("pulse-health");
        status.textContent = error.message;
        status.hidden = false;
    }
}

hours.addEventListener("change", refresh);
document.getElementById("refresh").addEventListener("click", refresh);
refresh();
