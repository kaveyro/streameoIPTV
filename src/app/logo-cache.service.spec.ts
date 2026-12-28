import { LogoCacheService } from "./logo-cache.service";
import { callsOf, mockTauri, resetTauri } from "../testing/test-helpers";

describe("LogoCacheService", () => {
  afterEach(() => resetTauri());

  it("keeps the 500 logos used last", async () => {
    const calls = mockTauri({ get_cached_logo: (args: Record<string, unknown>) => args["url"] });
    const service = new LogoCacheService();
    for (let i = 0; i < 500; i++) await service.getLogo(`logo-${i}`);
    // Used again: the next one to go is logo-1.
    await service.getLogo("logo-0");
    await service.getLogo("logo-500");
    expect(callsOf(calls, "get_cached_logo").length).toBe(501);
    await service.getLogo("logo-0");
    expect(callsOf(calls, "get_cached_logo").length).toBe(501);
    await service.getLogo("logo-1");
    expect(callsOf(calls, "get_cached_logo").length).toBe(502);
  });

  it("answers with the remote URL and tries again after a failure", async () => {
    const calls = mockTauri({
      get_cached_logo: () => {
        throw "offline";
      },
    });
    const service = new LogoCacheService();
    expect(await service.getLogo("http://host/a.png")).toBe("http://host/a.png");
    await service.getLogo("http://host/a.png");
    expect(callsOf(calls, "get_cached_logo").length).toBe(2);
  });
});
