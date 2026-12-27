const $ = (id) => document.getElementById(id);
const headings = {
    top_requests: "Top request routes",
    slow_requests: "Slow requests",
    slow_jobs: "Slow jobs",
    slow_queries: "Slow queries",
    exceptions: "Exceptions",
    cache: "Cache",
    slow_outbound_requests: "Slow outbound calls",
    usage_requests: "Most active request actors",
    usage_slow_requests: "Actors with the most slow requests",
    usage_jobs: "Most active job dispatchers",
};

function row(values) {
    const element = document.createElement("tr");
    for (const value of values) element.insertCell().textContent = value;
    return element;
}

function observed(value, estimated) {
    return estimated ? "≈ " + Math.round(value) : value;
}

function aggregateRow([name, stats]) {
    const count = (value) => observed(value, stats.estimated);
    return row([
        name, count(stats.count), count(stats.failures), count(stats.slow),
        stats.measured ? (stats.total_duration_ms / stats.measured).toFixed(1) : "—",
    ]);
}

function card(title, columns, rows) {
    const table = document.createElement("table");
    table.createCaption().textContent = title;
    const header = table.createTHead().insertRow();
    for (const title of columns) {
        const heading = document.createElement("th");
        heading.scope = "col";
        heading.textContent = title;
        header.append(heading);
    }
    table.createTBody().append(...rows);
    return table;
}

function groupCards(snapshot) {
    const cards = [];
    for (const [key, title] of Object.entries(headings)) {
        const records = snapshot.cards?.[key];
        if (!records?.length) continue;
        if (key === "cache") {
            cards.push(card(title, ["Cache", "Hits", "Misses", "Hit rate"], records.map(([label, stats]) => {
                const lookups = stats.cache_hits + stats.cache_misses;
                return row([label, observed(stats.cache_hits, stats.estimated), observed(stats.cache_misses, stats.estimated),
                    lookups ? (100 * stats.cache_hits / lookups).toFixed(1) + "%" : "—"]);
            })));
        } else {
            cards.push(card(title, ["Label", "Count", "Failures", "Slow", "Average time (ms)"], records.map(aggregateRow)));
        }
    }
    if (snapshot.disks?.length) {
        cards.push(card("Disk usage", ["Server", "Disk", "Last sample", "Used space"],
            snapshot.disks.map(disk => row([
                disk.node, disk.disk, new Date(disk.recorded_at * 1000).toLocaleString(),
                disk.total_bytes ? (100 * disk.used_bytes / disk.total_bytes).toFixed(1) + "%" : "—",
            ]))));
    }
    if (snapshot.queues?.length) {
        cards.push(card("Queues", ["Queue", "Queued", "Processing events", "Completed", "Released", "Failed"],
            snapshot.queues.map(({queue, queued, processing, completed, released, failed, estimated}) =>
                row([queue, ...[queued, processing, completed, released, failed].map(count => observed(count, estimated))]))));
    }
    return cards;
}

export function renderPulse(snapshot) {
    $("pulse").replaceChildren(...Object.entries(snapshot.groups).map(aggregateRow));
    $("distributed-pulse").hidden = !snapshot.servers;
    $("pulse-cards").replaceChildren(...groupCards(snapshot));
    $("servers").replaceChildren(...(snapshot.servers ?? []).map(server => row([
        server.node, new Date(server.recorded_at * 1000).toLocaleString(),
        server.cpu_percent.toFixed(1) + "%",
        server.total_memory_bytes ? (100 * server.used_memory_bytes / server.total_memory_bytes).toFixed(1) + "%" : "—",
    ])));
    $("pulse-health").hidden = !snapshot.local_write_errors;
    $("pulse-health").textContent = (snapshot.local_write_errors ?? 0) + " recording errors on this node";
}
