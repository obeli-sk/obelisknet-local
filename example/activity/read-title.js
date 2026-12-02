// Opens a session, loads `url`, reads its title and closes the session.
export default async function readTitle(url, debug) {
    const root = process.env["BROWSER_URL"]?.replace(/\/$/, "");
    if (!root) throw "BROWSER_URL is not set";
    const session = await call("POST", `${root}/v1/sessions`, {
        ttl_s: 60,
        target: debug ? "debug" : "allowed",
    });
    try {
        const batch = await call("POST", `${root}/v1/sessions/${session.id}/steps`, {
            steps: [{ op: "goto", url }],
        });
        const failed = batch.results.find((result) => result.error);
        if (failed) throw `${failed.op} failed: ${failed.error}`;
        if (batch.denied_requests.length) throw `denied: ${batch.denied_requests.join(", ")}`;
        return batch.title;
    } finally {
        await fetch(`${root}/v1/sessions/${session.id}`, { method: "DELETE" });
    }
}

async function call(method, url, body) {
    const response = await fetch(url, {
        method,
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
    });
    const text = await response.text();
    if (!response.ok) throw `${method} ${url}: HTTP ${response.status}: ${text}`;
    return JSON.parse(text);
}
