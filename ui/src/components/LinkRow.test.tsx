import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { Link, MemoryRouter, useLocation } from "react-router";
import LinkRow from "./LinkRow";

function Path() {
  return <output>{useLocation().pathname}</output>;
}

function renderRow(onExpand = vi.fn()) {
  render(
    <MemoryRouter initialEntries={["/list"]}>
      <Path />
      <table>
        <tbody>
          <LinkRow>
            <td>
              <button onClick={onExpand}>expand</button>
              <Link className="rowlink" to="/detail">
                api
              </Link>
            </td>
            <td>42ms</td>
          </LinkRow>
        </tbody>
      </table>
    </MemoryRouter>,
  );
  return onExpand;
}

const path = () => screen.getByRole("status").textContent;

afterEach(() => window.getSelection()?.removeAllRanges());

describe("LinkRow", () => {
  it("follows the row's link when another cell is clicked", () => {
    renderRow();
    fireEvent.click(screen.getByText("42ms"));
    expect(path()).toBe("/detail");
  });

  it("still follows the link when it is clicked directly", () => {
    renderRow();
    fireEvent.click(screen.getByRole("link"));
    expect(path()).toBe("/detail");
  });

  it("does not navigate when the click ends a text selection", () => {
    renderRow();
    const cell = screen.getByText("42ms");
    window.getSelection()?.selectAllChildren(cell);
    fireEvent.click(cell);
    expect(path()).toBe("/list");
  });

  it("leaves other controls in the row alone", () => {
    const onExpand = renderRow();
    fireEvent.click(screen.getByRole("button"));
    expect(onExpand).toHaveBeenCalledOnce();
    expect(path()).toBe("/list");
  });

  it.each(["metaKey", "ctrlKey", "shiftKey", "altKey"])("ignores %s clicks", (key) => {
    renderRow();
    fireEvent.click(screen.getByText("42ms"), { [key]: true });
    expect(path()).toBe("/list");
  });
});
