import {
    authorization, busy, checked, field, installThreadPicker, notifyChat,
    selectedAttachments, showTurns, tabState, uploadAttachments,
} from "./chat-common.js";

const endpoint = "/review/threads";
const tab = tabState("review");
const threadPath = (id) => endpoint + "/" + encodeURIComponent(id);
let approval;
let oldest;
let staged;

field("thread").value = tab.read().thread ?? "";
field("thread").placeholder = "New conversation";
field("attachment-picker").hidden = false;

function renderApproval(value) {
    approval = value;
    field("approval").hidden = !value;
    if (!value) return;
    field("approval-tool").textContent = value.tool;
    field("approval-arguments").textContent = JSON.stringify(value.arguments, null, 2);
    field("approve").hidden = value.phase !== "pending";
    field("reject").hidden = value.phase !== "pending";
    field("continue").hidden = value.phase !== "ready";
    field("status").textContent = value.phase === "executing"
        ? "The tool call is still in progress." : "Review the tool request";
}

async function guard(callback) {
    busy(true);
    try { await callback(authorization()); }
    catch (error) { field("status").textContent = error.message; }
    finally { busy(false); }
}

async function history(id, headers, before) {
    const path = threadPath(id);
    const metadata = await (await checked(path, { headers })).json();
    const end = before ? before - 1 : metadata.revision;
    const after = Math.max(0, end - 100);
    const rows = await (await checked(path + "/turns?after=" + after, { headers })).json();
    const turns = rows.filter((row) => row.revision <= end).map((row) => ({
        prompt: row.prompt, reply: row.response.content.map((part) => part.text ?? "").join(""),
        revision: row.revision,
    }));
    showTurns(turns, Boolean(before));
    oldest = turns[0]?.revision;
    field("older").hidden = !oldest || oldest <= 1;
    tab.update({ thread: id });
    if (!before) {
        field("status").textContent = turns.length ? "" : "No messages yet";
        renderApproval(await (await checked(path + "/approval", { headers })).json());
    }
    return metadata.revision;
}

function clearDraft() {
    field("message").value = "";
    field("attachments").value = "";
    staged = undefined;
}

field("attachments").addEventListener("change", () => { staged = undefined; });
field("thread").addEventListener("input", () => {
    renderApproval(null);
    field("conversation").replaceChildren();
    field("older").hidden = true;
});
field("load").addEventListener("click", () => guard(async (headers) => {
    const id = field("thread").value.trim();
    if (!id) throw new Error("Enter the thread ID to load its history.");
    await history(id, headers);
}));
field("older").addEventListener("click", () => guard(async (headers) => {
    if (oldest > 1) await history(field("thread").value.trim(), headers, oldest);
}));
field("new").addEventListener("click", () => {
    tab.update({ thread: null });
    field("thread").value = "";
    field("conversation").replaceChildren();
    field("older").hidden = true;
    clearDraft();
    renderApproval(null);
    field("status").textContent = "New conversation";
    field("message").focus();
});

field("chat").addEventListener("submit", (event) => {
    event.preventDefault();
    guard(async (headers) => {
        const prompt = field("message").value.trim();
        if (!prompt) return;
        const files = selectedAttachments();
        if (!field("thread").value.trim()) {
            const thread = await (await checked(endpoint, { method: "POST", headers })).json();
            field("thread").value = thread.id;
        }
        const id = field("thread").value.trim();
        const path = threadPath(id);
        const revision = await history(id, headers);
        if (approval) throw new Error("Finish the pending tool request before sending a new message.");
        if (!staged || staged.id !== id || staged.prompt !== prompt) staged = { id, prompt, attachments: [] };
        await uploadAttachments(path + "/attachments", headers, files, staged.attachments);
        field("status").textContent = "Waiting for assistant";
        const result = await (await checked(path + "/turns", {
            method: "POST", headers: { ...headers, "Content-Type": "application/json" },
            body: JSON.stringify({ revision, prompt, attachments: staged.attachments }),
        })).json();
        clearDraft();
        if (result.state === "awaiting_approval") {
            renderApproval(result.data);
        } else {
            await history(id, headers);
            field("status").textContent = "Reply received";
            notifyChat("turn-committed", {thread: id, revision: result.data.revision});
        }
    });
});

async function resume(headers, request) {
    const base = threadPath(request.thread_id) + "/approvals/" + encodeURIComponent(request.id);
    const turn = await (await checked(base + "/resume", { method: "POST", headers })).json();
    await history(request.thread_id, headers);
    field("status").textContent = "Reply received";
    notifyChat("turn-committed", {thread: request.thread_id, revision: turn.revision});
}

function decide(decision) {
    return guard(async (headers) => {
        if (approval?.phase !== "pending") return;
        const request = approval;
        const path = threadPath(request.thread_id) + "/approvals/" + encodeURIComponent(request.id);
        const result = await (await checked(path + "/decision", {
            method: "POST", headers: { ...headers, "Content-Type": "application/json" },
            body: JSON.stringify({ decision }),
        })).json();
        renderApproval(result);
        notifyChat("tool-decision", {thread: request.thread_id, id: request.id, decision: result.decision, phase: result.phase});
        if (result.phase === "ready") await resume(headers, result);
    });
}

field("approve").addEventListener("click", () => decide("approve"));
field("reject").addEventListener("click", () => decide("reject"));
field("continue").addEventListener("click", () => guard(async (headers) => {
    if (approval?.phase === "ready") await resume(headers, approval);
}));
installThreadPicker(endpoint, guard, history);
