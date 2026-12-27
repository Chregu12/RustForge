import {
    authorization, busy, checked, field, installThreadPicker, notifyChat, selectedAttachments,
    showTurns, tabState, uploadAttachments,
} from "./chat-common.js";

const endpoint = "/converse/assistant/web";
const tab = tabState("queued");
field("thread").value = tab.read().thread ?? "";
field("thread").placeholder = "New conversation";
field("attachment-picker").hidden = false;
field("attachments").addEventListener("change", () => { pending = undefined; });
let pending;
let oldest;

function showResume() {
    const { thread, job } = tab.read();
    field("resume").hidden = !job || thread !== field("thread").value.trim();
}

async function history(thread, headers, before) {
    const query = before ? "?before=" + encodeURIComponent(before) : "";
    const url = "/web/threads/" + encodeURIComponent(thread) + "/turns" + query;
    const result = await (await checked(url, { headers })).json();
    showTurns(result.turns, Boolean(before));
    oldest = result.turns[0]?.sequence;
    field("older").hidden = !result.has_older;
    if (tab.read().thread !== thread) tab.update({ thread, job: null });
    showResume();
    if (!before && !result.turns.length) field("status").textContent = "No messages yet";
}

async function waitForReply(thread, id, headers) {
    field("status").textContent = "Waiting for assistant";
    for (let poll = 0; poll < 120; poll++) {
        const response = await checked(endpoint + "/jobs/" + encodeURIComponent(id), { headers });
        const job = await response.json();
        if (job.phase === "failed") {
            tab.update({ job: null });
            showResume();
            pending = undefined;
            throw new Error("The assistant could not process this message.");
        }
        if (job.phase === "completed") {
            await history(thread, headers);
            tab.update({ job: null });
            showResume();
            field("message").value = "";
            field("attachments").value = "";
            field("status").textContent = "Reply received";
            notifyChat("turn-committed", {thread, job: id});
            pending = undefined;
            return;
        }
        await new Promise((resolve) => setTimeout(resolve, 500));
    }
    throw new Error("The message is still queued. Resume waiting to check its reply.");
}

async function guard(callback) {
    busy(true);
    try { await callback(authorization()); }
    catch (error) { field("status").textContent = error.message; }
    finally { busy(false); }
}

field("chat").addEventListener("submit", (event) => {
    event.preventDefault();
    guard(async (headers) => {
        const text = field("message").value.trim();
        if (!text) return;
        const files = selectedAttachments();
        const threadId = field("thread").value.trim() || crypto.randomUUID();
        field("thread").value = threadId;
        const queued = tab.read();
        if (queued.job && queued.thread === threadId) {
            throw new Error("Resume the queued message before sending another in this thread.");
        }
        if (!pending || pending.text !== text || pending.thread_id !== threadId) {
            pending = { text, thread_id: threadId, event_id: crypto.randomUUID(), attachments: [] };
        }
        await uploadAttachments(endpoint + "/threads/" + encodeURIComponent(threadId) + "/attachments",
            headers, files, pending.attachments);
        const response = await checked(endpoint, {
            method: "POST",
            headers: { ...headers, "Content-Type": "application/json" },
            body: JSON.stringify(pending),
        });
        const receipt = await response.json();
        tab.update({ thread: threadId, job: receipt.id });
        showResume();
        await waitForReply(threadId, receipt.id, headers);
    });
});

field("load").addEventListener("click", () => guard(async (headers) => {
    const thread = field("thread").value.trim();
    if (!thread) throw new Error("Enter the thread ID to load its history.");
    field("status").textContent = "";
    await history(thread, headers);
}));
field("older").addEventListener("click", () => guard(async (headers) => {
    if (oldest) await history(field("thread").value.trim(), headers, oldest);
}));
field("new").addEventListener("click", () => {
    pending = undefined;
    tab.update({ thread: null, job: null });
    field("thread").value = "";
    field("attachments").value = "";
    field("conversation").replaceChildren();
    field("older").hidden = true;
    showResume();
    field("status").textContent = "New conversation";
    field("message").focus();
});
field("resume").addEventListener("click", () => guard(async (headers) => {
    const { thread, job } = tab.read();
    if (job && thread === field("thread").value.trim()) await waitForReply(thread, job, headers);
}));
field("thread").addEventListener("input", () => {
    field("older").hidden = true;
    field("conversation").replaceChildren();
    showResume();
});
showResume();

installThreadPicker(endpoint + "/threads", guard, history);
