// Opt-in browser integration. Requires Node 22+, an rf-agent-kit binary and Chrome.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const kit = process.env.RF_AGENT_KIT_TEST_BIN;
const chrome = process.env.RF_AGENT_KIT_TEST_CHROME;
if (!kit || !chrome) throw new Error("Set RF_AGENT_KIT_TEST_BIN and RF_AGENT_KIT_TEST_CHROME.");
const scratch = await mkdtemp(join(tmpdir(), "rf-agent-browser-"));
const token = "rustforge-browser-fixture-token";
const children = [];
const cleanEnvironment = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
    !/^(RF_AGENT_|RF_SLACK_|RF_TELEGRAM_|RF_GITHUB_|RF_TEAMS_|OPENAI_|ANTHROPIC_|GEMINI_)/.test(key),
));

function spawnFixture(executable, args, env = process.env) {
    const child = spawn(executable, args, { env, stdio: ["ignore", "pipe", "pipe"] });
    const fixture = { child, output: "" };
    const capture = (data) => { fixture.output = (fixture.output + data.toString()).slice(-8000); };
    child.stdout.on("data", capture);
    child.stderr.on("data", capture);
    child.on("error", (error) => capture(error.message));
    children.push(fixture);
    return fixture;
}

async function until(check, context, timeout = 12000) {
    const end = Date.now() + timeout;
    do {
        const value = await check();
        if (value) return value;
        await delay(60);
    } while (Date.now() < end);
    throw new Error(context + "\n" + children.map((child) => child.output).join("\n"));
}

async function stop({ child }) {
    if (!child.pid || child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, "exit");
    child.kill();
    await Promise.race([exited, delay(2000, null, { ref: false })]);
    if (child.exitCode === null && child.signalCode === null) {
        child.kill("SIGKILL");
        await Promise.race([exited, delay(3000)]);
        if (child.exitCode === null && child.signalCode === null) {
            throw new Error("An isolated browser fixture failed to exit.");
        }
    }
}

function starter(mode, database) {
    return spawnFixture(kit, [mode], {
        ...cleanEnvironment,
        RF_AGENT_PROVIDER: "local",
        RF_AGENT_LISTEN: "127.0.0.1:0",
        RF_AGENT_WEB_TOKEN: token,
        RF_AGENT_DATABASE: database,
    });
}

let socket;
let reviewFixture;
try {
    const profile = join(scratch, "chrome-profile");
    spawnFixture(chrome, [
        "--headless",
        "--disable-gpu",
        "--disable-background-networking",
        "--disable-component-update",
        "--no-first-run",
        "--no-default-browser-check",
        "--proxy-server=http://127.0.0.1:1",
        "--proxy-bypass-list=127.0.0.1",
        "--remote-debugging-address=127.0.0.1",
        "--remote-debugging-port=0",
        "--user-data-dir=" + profile,
        "about:blank",
    ]);
    const port = await until(async () => {
        try { return (await readFile(join(profile, "DevToolsActivePort"), "utf8")).split("\n")[0]; }
        catch (error) { if (error.code !== "ENOENT") throw error; }
    }, "Chrome DevTools did not become ready");
    const tab = await until(async () => {
        const response = await fetch("http://127.0.0.1:" + port + "/json/list", {
            signal: AbortSignal.timeout(3000),
        });
        return (await response.json()).find((entry) => entry.type === "page");
    }, "Chrome tab unavailable");
    socket = new WebSocket(tab.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
        socket.addEventListener("open", resolve, { once: true });
        socket.addEventListener("error", reject, { once: true });
    });

    let nextId = 0;
    function inspect(method, params = {}) {
        const id = ++nextId;
        return new Promise((resolve, reject) => {
            const timer = setTimeout(() => {
                socket.removeEventListener("message", onMessage);
                reject(new Error("Chrome did not answer " + method));
            }, 3000);
            function onMessage(event) {
                const message = JSON.parse(event.data);
                if (message.id !== id) return;
                socket.removeEventListener("message", onMessage);
                clearTimeout(timer);
                if (message.error || message.result?.exceptionDetails) reject(new Error(method + " failed"));
                else resolve(message.result);
            }
            socket.addEventListener("message", onMessage);
            socket.send(JSON.stringify({ id, method, params }));
        });
    }
    const evaluate = async (expression) =>
        (await inspect("Runtime.evaluate", { expression, returnByValue: true })).result.value;
    const hasPage = () => evaluate("document.getElementById('chat') !== null");
    const setToken = () => evaluate("document.getElementById('token').value = " + JSON.stringify(token));
    const click = async (name) => {
        await evaluate("document.getElementById(" + JSON.stringify(name) + ").click()");
    };
    const send = async (prompt) => {
        await evaluate("document.getElementById('message').value = " + JSON.stringify(prompt));
        await click("send");
    };
    const transcript = () => evaluate(
        "Array.from(document.querySelectorAll('#conversation li'), node => node.textContent)",
    );
    const status = () => evaluate("document.getElementById('status').textContent");

    for (const mode of ["queued", "live"]) {
        const database = join(scratch, mode + ".sqlite");
        const receiver = starter(mode === "queued" ? "serve-http" : "serve-live", database);
        const address = await until(() => receiver.output.match(/Listening on (127\.0\.0\.1:\d+)/)?.[1],
            "Agent Kit did not become ready");
        const origin = "http://" + address;
        await inspect("Page.navigate", { url: origin });
        await until(() => evaluate(
            "location.origin === " + JSON.stringify(origin)
            + " && document.getElementById('thread')?.placeholder === 'New conversation'",
        ), "Agent Kit page unavailable");
        const assertReply = async (count) => {
            try {
                await until(async () => (await transcript()).length === 2 * count
                    && await status() === "Reply received", mode + " reply did not render");
            } catch (error) {
                throw new Error(error.message + "\nBrowser status: " + await status());
            }
        };

        await setToken();
        await send("First browser turn");
        let worker;
        if (mode === "queued") {
            await until(() => evaluate("!document.getElementById('resume').hidden"),
                "Queued receipt did not become resumable");
            const id = await evaluate("document.getElementById('thread').value");
            await inspect("Page.reload");
            await until(async () => await hasPage()
                && await evaluate("document.getElementById('token').value === ''")
                && await evaluate("!document.getElementById('resume').hidden"),
                "Queued job reference did not survive reload");
            assert.equal(await evaluate("document.getElementById('thread').value"), id);
            await setToken();
            worker = starter("worker", database);
            await click("resume");
        }
        await assertReply(1);
        assert.deepEqual(await transcript(), ["You: First browser turn", "Assistant: Local reply 1: First browser turn"]);

        const storage = await evaluate("JSON.stringify(sessionStorage)");
        assert.ok(!storage.includes(token));
        assert.ok(!storage.includes("First browser turn"));
        const id = await evaluate("document.getElementById('thread').value");
        await inspect("Page.reload");
        await until(async () => await hasPage()
            && await evaluate("document.getElementById('token').value === ''")
            && (await transcript()).length === 0, "Fresh chat page unavailable");
        assert.equal(await evaluate("document.getElementById('thread').value"), id);
        await setToken();
        await click("load");
        await until(async () => (await transcript()).length === 2, "Stored transcript did not reload");
        {
            assert.equal(await evaluate("document.getElementById('attachment-picker').hidden"), false);
            await evaluate(`(() => {
                const transfer = new DataTransfer();
                transfer.items.add(new File(["fixture attachment"], "fixture.txt", {type: "text/plain"}));
                const field = document.getElementById("attachments");
                field.files = transfer.files;
                field.dispatchEvent(new Event("change"));
            })()`);
        }
        await send("Second browser turn");
        await assertReply(2);
        assert.equal((await transcript())[3], "Assistant: Local reply 2: Second browser turn");
        {
            const files = (mode === "live" ? "/live/threads/" : "/converse/assistant/web/threads/") + id + "/attachments";
            const response = await fetch(origin + files, {
                headers: { Authorization: "Bearer " + token },
            });
            assert.equal(response.status, 200);
            const [uploaded] = await response.json();
            assert.equal(uploaded.name, "fixture.txt");
            const download = await fetch(origin + files + "/" + uploaded.id, {
                headers: { Authorization: "Bearer " + token },
            });
            assert.equal(await download.text(), "fixture attachment");
            assert.ok(!(await evaluate("JSON.stringify(sessionStorage)")).includes("fixture attachment"));
        }
        await click("threads");
        await until(() => evaluate(
            "Array.from(document.getElementById('thread-choice').options).some((option) => option.value === " + JSON.stringify(id) + ")"
        ), "Conversation inventory did not show the current thread");
        await click("new");
        assert.deepEqual(await transcript(), []);
        assert.equal(await evaluate("document.getElementById('thread').value"), "");
        await evaluate(`(() => {
            const select = document.getElementById("thread-choice");
            select.value = ${JSON.stringify(id)};
            select.dispatchEvent(new Event("change"));
        })()`);
        await until(async () => (await transcript()).length === 4, "Conversation selection did not restore history");
        if (worker) await stop(worker);
        await stop(receiver);
        console.log(mode + " authenticated chat sends, reloads and continues using persistent SQLite");
    }
    const executed = [];
    const resumed = [];
    const fakeMcpToken = "fixture-review-mcp-token";
    reviewFixture = createServer(async (request, response) => {
        try {
            const body = [];
            for await (const chunk of request) {
                body.push(chunk);
                if (body.reduce((size, item) => size + item.length, 0) > 1048576) {
                    response.writeHead(413).end();
                    return;
                }
            }
            const payload = JSON.parse(Buffer.concat(body).toString());
            const json = (value) => response.writeHead(200, {"content-type":"application/json"}).end(JSON.stringify(value));
            if (request.url === "/mcp") {
                if (request.headers.authorization !== "Bearer " + fakeMcpToken) {
                    response.writeHead(403).end();
                    return;
                }
                if (payload.method === "notifications/initialized") {
                    response.writeHead(202).end();
                    return;
                }
                let result;
                if (payload.method === "initialize") result = {
                    protocolVersion: payload.params.protocolVersion, capabilities: {tools:{}},
                    serverInfo: {name:"local-review-fixture",version:"1"},
                };
                if (payload.method === "tools/list") result = {tools:[{
                    name:"preview", description:"Preview a fixture change",
                    inputSchema:{type:"object", properties:{name:{type:"string"}}, required:["name"]},
                }]};
                if (payload.method === "tools/call" && payload.params.name === "preview") {
                    executed.push(payload.params.arguments);
                    result = {content:[{type:"text",text:"Local tool result"}],isError:false};
                }
                if (result) {
                    json({jsonrpc:"2.0",id:payload.id,result});
                    return;
                }
                response.writeHead(400).end();
                return;
            }
            if (request.url === "/ai/chat/completions") {
                const done = payload.messages.at(-1)?.role === "tool";
                if (done) resumed.push(payload);
                json({id:"fixture-review",model:"local-review",choices:[{
                    finish_reason:done ? "stop":"tool_calls",
                    message:done ? {role:"assistant",content:"Review complete"} : {
                        role:"assistant",content:null,tool_calls:[{
                            id:"fixture-tool-call",type:"function",function:{
                                name:"mcp_preview",arguments:JSON.stringify({name:"Fixture account"}),
                            },
                        }],
                    },
                }]});
                return;
            }
            response.writeHead(404).end();
        } catch {
            response.writeHead(400).end();
        }
    }).listen(0, "127.0.0.1");
    await once(reviewFixture, "listening");
    const fixtureOrigin = "http://127.0.0.1:" + reviewFixture.address().port;
    const reviewer = spawnFixture(kit, ["serve-review"], {
        ...cleanEnvironment,
        RF_AGENT_PROVIDER:"compatible",
        RF_AGENT_BASE_URL:fixtureOrigin + "/ai",
        RF_AGENT_LISTEN:"127.0.0.1:0",
        RF_AGENT_WEB_TOKEN:token,
        RF_AGENT_DATABASE:join(scratch, "review.sqlite"),
        RF_AGENT_MCP_REVIEW:"1",
        RF_AGENT_MCP_REVIEW_VERSION:"fixture-v1",
        RF_AGENT_MCP_URL:fixtureOrigin + "/mcp",
        RF_AGENT_MCP_TOKEN:fakeMcpToken,
        RF_AGENT_MCP_TOOLS:"preview",
    });
    const reviewerAddress = await until(() => reviewer.output.match(/Listening on (127\.0\.0\.1:\d+)/)?.[1],
        "Reviewed Agent Kit did not become ready");
    const reviewOrigin = "http://" + reviewerAddress;
    await inspect("Page.navigate", {url:reviewOrigin});
    await until(() => evaluate(
        "location.origin === " + JSON.stringify(reviewOrigin)
        + " && document.getElementById('thread')?.placeholder === 'New conversation'",
    ), "Reviewed Agent Kit page unavailable");
    await setToken();
    await evaluate(`(() => {
        const transfer = new DataTransfer();
        transfer.items.add(new File(["review attachment payload"], "review.txt", {type:"text/plain"}));
        const files = document.getElementById("attachments");
        files.files = transfer.files;
        files.dispatchEvent(new Event("change"));
    })()`);
    await send("Review with attachment");
    await until(() => evaluate("!document.getElementById('approval').hidden"),
        "Approval was not displayed before the tool call");
    assert.deepEqual(executed, []);
    assert.ok((await evaluate("document.getElementById('approval-arguments').textContent")).includes("Fixture account"));
    await inspect("Page.reload");
    await until(() => evaluate("document.getElementById('token')?.value === ''"), "Review page did not reload");
    await setToken();
    await click("load");
    await until(() => evaluate("!document.getElementById('approval').hidden"), "Pending approval did not reload");
    await evaluate(`(() => {
        window.reviewDecisionEvents = [];
        document.addEventListener("rustforge:tool-decision", event => window.reviewDecisionEvents.push(event.detail));
    })()`);
    await click("approve");
    await until(async () => await status() === "Reply received" && (await transcript()).length === 2,
        "Approved tool did not finish the turn");
    assert.deepEqual(executed, [{name:"Fixture account"}]);
    const reported = await evaluate("window.reviewDecisionEvents");
    assert.equal(reported[0].decision, "approve");
    assert.ok(!JSON.stringify(reported).includes("Fixture account"));
    assert.ok(JSON.stringify(resumed[0].messages).includes("review attachment payload"));

    await send("Reject this tool request");
    await until(() => evaluate("!document.getElementById('approval').hidden"), "Second approval was hidden");
    await click("reject");
    await until(async () => await status() === "Reply received" && (await transcript()).length === 4,
        "Rejected tool turn did not resume");
    assert.equal(executed.length, 1);
    assert.ok(JSON.stringify(resumed[1].messages).toLowerCase().includes("reject"));
    console.log("review browser with local MCP approves, rejects and reloads an attachment-bearing turn");
} finally {
    socket?.close();
    if (reviewFixture) {
        reviewFixture.close();
        reviewFixture.closeAllConnections();
    }
    await Promise.all(children.reverse().map(stop));
    await rm(scratch, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
}

// Cleanup has stopped the fixture processes and removed their temporary state.
// Close any idle HTTP client or debugging handles left by Node's networking runtime.
process.exit(0);
