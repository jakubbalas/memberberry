import { describe, expect, it } from "vitest";

import { DeviceOffline } from "./device-offline.svelte.js";

const serverVault = {
  server: true,
  online: true,
  pins: { vault: false, folders: [], notes: ["A.md"] },
  downloaded: ["A.md"],
  held: [],
};

function respond(status: number, body: unknown): typeof globalThis.fetch {
  return () => Promise.resolve(new Response(JSON.stringify(body), { status }));
}

describe("the desktop offline state", () => {
  it("is read from the app's endpoint for a server vault", async () => {
    const offline = new DeviceOffline({ vault: "work", fetch: respond(200, serverVault) });
    await offline.refresh();
    expect(offline.snapshot?.downloaded).toEqual(["A.md"]);
  });

  it("is absent on a server without the endpoint", async () => {
    const offline = new DeviceOffline({ vault: "work", fetch: respond(404, {}) });
    await offline.refresh();
    expect(offline.snapshot).toBeUndefined();
  });

  it("reports a refusal in the server's words", async () => {
    const offline = new DeviceOffline({ vault: "work", fetch: respond(409, { error: "The folder Projects is available offline." }) });
    const message = await offline.apply({ label: "Online only", kind: "note", path: "Projects/A.md", offline: false });
    expect(message).toBe("The folder Projects is available offline.");
  });

  it("retries a held note at the app's retry route and takes the state it answers with", async () => {
    const asked: string[] = [];
    const fetch: typeof globalThis.fetch = (input, init) => {
      asked.push(`${init?.method ?? "GET"} ${String(input)} ${String(init?.body ?? "")}`);
      return Promise.resolve(new Response(JSON.stringify({ ...serverVault, downloaded: ["A.md", "B.md"] }), { status: 200 }));
    };
    const offline = new DeviceOffline({ vault: "my work", fetch });
    const message = await offline.retry("B.md");
    expect([message, asked, offline.snapshot?.downloaded]).toEqual([
      undefined,
      ['POST /api/v1/vaults/my%20work/offline/retry {"path":"B.md"}'],
      ["A.md", "B.md"],
    ]);
  });

  it("reports why a retried note is still not synced", async () => {
    const offline = new DeviceOffline({ vault: "work", fetch: respond(409, { error: "Still not synced: The server would not accept it." }) });
    expect(await offline.retry("B.md")).toBe("Still not synced: The server would not accept it.");
  });

  it("says a retry could not be made when the app does not answer", async () => {
    const offline = new DeviceOffline({ vault: "work", fetch: () => Promise.reject(new Error("down")) });
    expect(await offline.retry("B.md")).toBe("Memberberry could not try this note again. Try again.");
  });

  it("stops re-reading when its watch is torn down", () => {
    const offline = new DeviceOffline({ vault: "work", fetch: respond(200, serverVault) });
    let cleared: unknown;
    const stop = offline.watch(
      ((() => 42) as unknown) as typeof setInterval,
      ((id: unknown) => {
        cleared = id;
      }) as typeof clearInterval,
    );
    stop();
    expect(cleared).toBe(42);
  });
});
