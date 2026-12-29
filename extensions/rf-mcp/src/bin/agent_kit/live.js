import {
    authorization, busy, checked, field, installThreadPicker, message, notifyChat,
    selectedAttachments, showTurns, tabState, uploadAttachments,
} from "./chat-common.js";

const endpoint = "/live/threads";
const tab = tabState("live");
field("thread").value = tab.read().thread ?? "";
field("thread").placeholder = "New conversation";
field("attachment-picker").hidden = false;
field("attachments").addEventListener("change", () => { pending = undefined; });
let pending;
let oldest;

async function events(response, consume) {
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let buffer = "";
    try {
        for (;;) {
            const { value, done } = await reader.read();
            if (done) return;
            buffer += value;
            for (let boundary; (boundary = /\r?\n\r?\n/.exec(buffer));) {
                const lines = buffer.slice(0, boundary.index).split(/\r?\n/);
                buffer = buffer.slice(boundary.index + boundary[0].length);
                const kind = lines.find((line) => line.startsWith("event: "))?.slice(7);
                const data = lines.filter((line) => line.startsWith("data: "))
                    .map((line) => line.slice(6)).join("\n");
                if (kind && data) consume(kind, JSON.parse(data));
            }
            if (buffer.length > 256000) throw new Error("The assistant event exceeded its size limit.");
        }
    } finally {
        await reader.cancel();
    }
}

const threadPath = (id) => endpoint + "/" + encodeURIComponent(id);
const replyText = (response) => response.content.map((part) => part.text ?? "").join("");

async function history(id, headers, before) {
    const thread = threadPath(id);
    const metadata = await (await checked(thread, { headers })).json();
    const end = before ? before - 1 : metadata.revision;
    const after = Math.max(0, end - 100);
    const rows = await (await checked(thread + "/turns?after=" + after, { headers })).json();
    const turns = rows.filter((entry) => entry.revision <= end).map((entry) => ({
        prompt: entry.prompt,
        reply: replyText(entry.response),
        revision: entry.revision,
    }));
    showTurns(turns, Boolean(before));
    oldest = turns[0]?.revision;
    field("older").hidden = !oldest || oldest <= 1;
    tab.update({ thread: id });
    if (!before && !turns.length) field("status").textContent = "No messages yet";
    return metadata.revision;
}

async function guard(callback) {
    busy(true);
    try { await callback(authorization()); }
    catch (error) { field("status").textContent = error.message; }
    finally { busy(false); }
}

field("load").addEventListener("click", () => guard(async (headers) => {
    const id = field("thread").value.trim();
    if (!id) throw new Error("Enter the thread ID to load its history.");
    field("status").textContent = "";
    await history(id, headers);
}));
field("older").addEventListener("click", () => guard(async (headers) => {
    if (oldest > 1) await history(field("thread").value.trim(), headers, oldest);
}));
field("new").addEventListener("click", () => {
    pending = undefined;
    tab.update({ thread: null });
    field("thread").value = "";
    field("attachments").value = "";
    field("conversation").replaceChildren();
    field("older").hidden = true;
    field("status").textContent = "New conversation";
    field("message").focus();
});
field("thread").addEventListener("input", () => {
    field("conversation").replaceChildren();
    field("older").hidden = true;
});

field("chat").addEventListener("submit", (event) => {
    event.preventDefault();
    guard(async (headers) => {
        const text = field("message").value.trim();
        if (!text) return;
        const files = selectedAttachments();
        if (!field("thread").value.trim()) {
            const response = await checked(endpoint, { method: "POST", headers });
            field("thread").value = (await response.json()).id;
        }
        const id = field("thread").value.trim();
        const thread = threadPath(id);
        if (!pending || pending.id !== id || pending.text !== text) {
            const revision = await history(id, headers);
            pending = { id, text, revision, key: crypto.randomUUID(), attachments: [] };
        }
        await uploadAttachments(thread + "/attachments", headers, files, pending.attachments);
        const response = await checked(thread + "/stream", {
            method: "POST",
            headers: { ...headers, "Content-Type": "application/json", "Idempotency-Key": pending.key },
            body: JSON.stringify({ prompt: text, revision: pending.revision, attachments: pending.attachments }),
        });
        const partial = message("Assistant", "");
        field("conversation").append(partial);
        let reply = "";
        let revision;
        field("status").textContent = "Waiting for assistant";
        try {
            await events(response, (kind, data) => {
                if (kind === "commit") revision = data.revision;
                if (kind === "error") throw new Error("Assistant request failed (" + data.code + ")");
                if (kind === "progress" && data.type === "text") {
                    reply += data.delta;
                    partial.textContent = "Assistant: " + reply;
                }
                if (kind === "progress" && data.type === "tool_finished") {
                    notifyChat("tool-finished", {thread: id, id: data.id, failed: data.failed});
                }
                if (kind === "progress" && data.type === "tool_started") {
                    field("status").textContent = "Using " + data.name;
                }
            });
            if (revision === undefined) throw new Error("Connection closed. Send again to recover this turn.");
            await history(id, headers);
            pending = undefined;
            field("message").value = "";
            field("attachments").value = "";
            field("status").textContent = "Reply received";
            notifyChat("turn-committed", {thread: id, revision});
        } finally {
            partial.remove();
        }
    });
});

installThreadPicker(endpoint, guard, history);
