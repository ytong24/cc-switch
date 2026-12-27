import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
const listeners = vi.hoisted(
  () => new Set<(event: { payload: unknown }) => void>(),
);
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (_: string, handler: (event: { payload: unknown }) => void) => {
    listeners.add(handler);
    return () => listeners.delete(handler);
  },
}));

import { queryClient } from "@/lib/query/queryClient";
import { RemoteBridge, type RemoteStatus } from "./RemoteBridge";

const status = (change: Partial<RemoteStatus>): RemoteStatus => ({
  phase: "local",
  host: "",
  message: null,
  log: null,
  progress: null,
  canUseCurrent: false,
  askingForFolder: null,
  ...change,
});

const reload = vi.fn();

async function show(change: Partial<RemoteStatus>) {
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "remote_bridge_status") return status(change);
    if (cmd === "remote_bridge_hosts") return ["home", "work"];
    return null;
  });
  render(<RemoteBridge reload={reload} />);
  await waitFor(() => expect(listeners.size).toBe(1));
}

const push = (change: Partial<RemoteStatus>) =>
  act(async () =>
    listeners.forEach((send) => send({ payload: status(change) })),
  );

const press = (name: RegExp) =>
  act(async () => {
    fireEvent.click(screen.getByRole("button", { name }));
  });

describe("RemoteBridge", () => {
  beforeEach(() => {
    invoke.mockReset();
    reload.mockReset();
    listeners.clear();
  });

  it("connects to the entered host and reloads the page", async () => {
    await show({});
    await press(/connect to a server/i);
    fireEvent.change(screen.getByLabelText("Server"), {
      target: { value: " home " },
    });
    await press(/^connect$/i);
    expect(invoke).toHaveBeenCalledWith("remote_bridge_connect", {
      host: "home",
    });
    expect(reload).toHaveBeenCalledOnce();
  });

  it("shows why a host was refused and stays on the page", async () => {
    await show({});
    invoke.mockRejectedValue("Enter a host name");
    await press(/connect to a server/i);
    fireEvent.change(screen.getByLabelText("Server"), {
      target: { value: "-x" },
    });
    await press(/^connect$/i);
    expect(screen.getByRole("alert")).toHaveTextContent("Enter a host name");
    expect(reload).not.toHaveBeenCalled();
  });

  it("covers the page while connecting or installing, with a way out", async () => {
    await show({ phase: "connecting", host: "home" });
    expect(await screen.findByRole("dialog")).toHaveTextContent(
      "Connecting to home",
    );
    await push({
      phase: "installing",
      host: "home",
      message: "Building",
      progress: 0.5,
      canUseCurrent: true,
    });
    expect(screen.getByRole("progressbar")).toHaveAttribute(
      "aria-valuenow",
      "50",
    );
    await press(/current version/i);
    expect(invoke).toHaveBeenCalledWith("remote_bridge_use_current");
    await press(/instead/i);
    expect(invoke).toHaveBeenCalledWith("remote_bridge_disconnect");
    expect(reload).toHaveBeenCalledOnce();
  });

  it("does not let a slow first answer hide a newer change", async () => {
    let answer = (_: RemoteStatus) => {};
    invoke.mockImplementation(
      () => new Promise<RemoteStatus>((resolve) => (answer = resolve)),
    );
    render(<RemoteBridge reload={reload} />);
    await waitFor(() => expect(invoke).toHaveBeenCalledOnce());
    await push({ phase: "connected", host: "home" });
    await act(async () =>
      answer(status({ phase: "connecting", host: "home" })),
    );
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("shows the command that needs a password and opens a terminal for it", async () => {
    await show({
      phase: "needsPackages",
      host: "home",
      message: "sudo apt-get install xvfb",
    });
    expect(
      await screen.findByText("sudo apt-get install xvfb"),
    ).toBeInTheDocument();
    await press(/open terminal/i);
    expect(invoke).toHaveBeenCalledWith("remote_bridge_install_packages");
  });

  it("lets the user decide when another app has installed its version", async () => {
    await show({ phase: "replaced", host: "home" });
    expect(await screen.findByRole("dialog")).toHaveTextContent(
      /different version .* home/i,
    );
    expect(screen.queryByRole("button", { name: /try again/i })).toBeNull();
    await press(/use the server's version/i);
    expect(invoke).toHaveBeenLastCalledWith("remote_bridge_use_current");
    await press(/replace it/i);
    expect(invoke).toHaveBeenLastCalledWith("remote_bridge_replace");
    await press(/instead/i);
    expect(invoke).toHaveBeenLastCalledWith("remote_bridge_disconnect");
  });

  it("shows the reason and the build log after a failure", async () => {
    await show({
      phase: "failed",
      host: "home",
      message: "Building failed.",
      log: "error[E0425]",
    });
    expect(await screen.findByRole("dialog")).toHaveTextContent(
      "Building failed.",
    );
    expect(screen.getByText("error[E0425]")).toBeInTheDocument();
    await press(/try again/i);
    expect(invoke).toHaveBeenCalledWith("remote_bridge_retry");
  });

  it("leaves the page usable during an outage and refreshes its data afterwards", async () => {
    const refresh = vi
      .spyOn(queryClient, "invalidateQueries")
      .mockResolvedValue();
    await show({ phase: "connected", host: "home" });
    await push({ phase: "reconnecting", host: "home" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(
      screen.getByRole("button", { name: /reconnecting to home/i }),
    ).toBeInTheDocument();
    expect(refresh).not.toHaveBeenCalled();
    await push({ phase: "connected", host: "home" });
    expect(refresh).toHaveBeenCalledOnce();
    expect(reload).not.toHaveBeenCalled();
  });

  it("closes the panel with Escape wherever the focus is, without the page noticing", async () => {
    const page = vi.fn();
    window.addEventListener("keydown", page);
    await show({ phase: "connected", host: "home" });
    await press(/^home$/);
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(page).not.toHaveBeenCalled();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(page).toHaveBeenCalledOnce();
    window.removeEventListener("keydown", page);
  });

  it("asks for a folder on the server until it gets a valid one or is cancelled", async () => {
    await show({ phase: "connected", host: "home", askingForFolder: "/srv" });
    const input = await screen.findByLabelText(/folder on home/i);
    expect(input).toHaveValue("/srv");
    invoke.mockRejectedValueOnce("/nope: not found");
    fireEvent.change(input, { target: { value: "/nope" } });
    await press(/^choose$/i);
    expect(screen.getByRole("alert")).toHaveTextContent("/nope: not found");
    await press(/cancel/i);
    expect(invoke).toHaveBeenLastCalledWith("remote_bridge_answer_path", {
      path: null,
    });
  });
});
