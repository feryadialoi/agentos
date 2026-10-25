import "@testing-library/jest-dom/vitest";

// jsdom lacks EventSource; stream tests assert via mocked constructors.
if (typeof globalThis.EventSource === "undefined") {
  class MockEventSource {
    static instances: MockEventSource[] = [];
    url: string;
    onerror: ((event: unknown) => void) | null = null;
    addEventListener = () => {};
    close = () => {};
    constructor(url: string) {
      this.url = url;
      MockEventSource.instances.push(this);
    }
  }
  (globalThis as { EventSource?: unknown }).EventSource = MockEventSource;
}
