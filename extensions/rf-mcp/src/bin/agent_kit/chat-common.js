export const field = (id) => document.getElementById(id);

export function authorization() {
    const token = field("token").value;
    if (!token) throw new Error("Enter your access token.");
    return { Authorization: "Bearer " + token };
}

export async function checked(url, options) {
    const response = await fetch(url, { cache: "no-store", ...options });
    if (!response.ok) {
        if (response.status === 401 || response.status === 403) {
            throw new Error("The access token was rejected.");
        }
        throw new Error("Request failed (" + response.status + ")");
    }
    return response;
}

export function message(author, text) {
    const entry = document.createElement("li");
    entry.textContent = author + ": " + text;
    return entry;
}

// Persist only opaque thread and job references. Tokens and transcript content
// remain in the current page and are reloaded through the authenticated APIs.
export function tabState(mode) {
    const key = "rustforge-agent-kit:" + mode;
    function read() {
        try { return JSON.parse(sessionStorage.getItem(key)) ?? {}; }
        catch { return {}; }
    }
    return {
        read,
        update(values) {
            try { sessionStorage.setItem(key, JSON.stringify({ ...read(), ...values })); }
            catch { /* browser storage may be disabled */ }
        },
    };
}

export function busy(entered) {
    for (const id of ["send", "load", "new", "older", "resume", "thread", "token", "message", "attachments", "threads", "thread-choice", "thread-more", "approve", "reject", "continue"]) {
        field(id).disabled = entered;
    }
}

export function showTurns(turns, prepend = false) {
    const messages = turns.flatMap(({prompt, reply}) => [
        message("You", prompt),
        message("Assistant", reply),
    ]);
    if (prepend) field("conversation").prepend(...messages);
    else field("conversation").replaceChildren(...messages);
}


export function selectedAttachments() {
    const files = Array.from(field("attachments").files);
    if (files.length > 4 || files.some((file) => file.size > 2 * 1024 * 1024)
        || files.reduce((sum, file) => sum + file.size, 0) > 4 * 1024 * 1024) {
        throw new Error("Attach at most four files, up to 2 MB each and 4 MB total.");
    }
    return files;
}

export async function uploadAttachments(url, headers, files, ids) {
    for (const file of files.slice(ids.length)) {
        field("status").textContent = "Uploading attachment";
        const body = new FormData();
        body.append("file", file);
        const upload = await checked(url, { method: "POST", headers, body });
        ids.push((await upload.json()).id);
    }
}


export function installThreadPicker(endpoint, guard, history) {
    let before;
    const select = field("thread-choice");
    async function show(headers, older) {
        const path = older && before ? endpoint + "?before=" + encodeURIComponent(before) : endpoint;
        const page = await (await checked(path, { headers })).json();
        if (!older) select.replaceChildren(new Option("Choose a conversation", ""));
        for (const thread of page.threads) {
            select.add(new Option(thread.id + " (" + thread.revision + " turns)", thread.id));
        }
        before = page.before;
        field("thread-picker").hidden = false;
        field("thread-more").hidden = !before;
        if (!older && !page.threads.length) field("status").textContent = "No conversations yet";
    }
    field("threads").addEventListener("click", () => guard((headers) => show(headers, false)));
    field("thread-more").addEventListener("click", () => guard((headers) => show(headers, true)));
    select.addEventListener("change", () => guard(async (headers) => {
        if (!select.value) return;
        field("thread").value = select.value;
        await history(select.value, headers);
    }));
    field("token").addEventListener("input", () => {
        field("thread-picker").hidden = true;
        select.replaceChildren();
    });
}

export function notifyChat(kind, detail) {
    field("chat").dispatchEvent(new CustomEvent("rustforge:" + kind, { detail, bubbles: true }));
}
