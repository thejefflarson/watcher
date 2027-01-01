import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import TraceWaterfall from "./TraceWaterfall";

vi.mock("../api", () => ({
  getTrace: vi.fn().mockResolvedValue([
    {
      trace_id: "abc123",
      span_id: "1111111111111111",
      parent_span_id: null,
      service: "api",
      name: "GET /checkout",
      kind: 2,
      start_time: "2026-07-18T12:00:00.000Z",
      end_time: "2026-07-18T12:00:00.042Z",
      duration_ms: 42,
      status_code: 1,
      status_message: null,
      attributes: {},
    },
  ]),
}));

function renderWithSpan(spanId: string) {
  render(
    <MemoryRouter initialEntries={[`/traces/abc123?span=${spanId}`]}>
      <TraceWaterfall traceId="abc123" onBack={() => {}} />
    </MemoryRouter>,
  );
}

describe("TraceWaterfall ?span=", () => {
  it("opens the detail of a span that is in the trace", async () => {
    renderWithSpan("1111111111111111");
    expect(await screen.findByText("logs for this span ↗")).toBeTruthy();
    expect(screen.queryByText(/isn't in this trace/)).toBeNull();
  });

  it("keeps the waterfall and says so when the span is not in the trace", async () => {
    renderWithSpan("2222222222222222");
    expect(await screen.findByText(/isn't in this trace/)).toBeTruthy();
    expect(screen.getByRole("button", { name: /GET \/checkout/ })).toBeTruthy();
    expect(screen.queryByText("logs for this span ↗")).toBeNull();
  });
});
