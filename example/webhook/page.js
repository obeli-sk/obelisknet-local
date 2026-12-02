export default function handle(_request) {
    return new Response("<!doctype html><title>Hello from Obelisk</title><h1>Hello from Obelisk</h1>", {
        headers: { "content-type": "text/html" },
    });
}
