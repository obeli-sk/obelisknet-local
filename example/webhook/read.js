import { readTitle } from "browser-example:demo/activity";

export default function handle(request) {
    const params = new URL(request.url).searchParams;
    const url = params.get("url");
    if (!url) return new Response("missing ?url=\n", { status: 400 });
    try {
        return new Response(readTitle(url, params.get("debug") === "true") + "\n");
    } catch (err) {
        return new Response(`failed: ${err}\n`, { status: 502 });
    }
}
