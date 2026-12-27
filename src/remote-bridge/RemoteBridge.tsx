import {
  type FormEvent,
  type ReactNode,
  useCallback,
  useEffect,
  useRef,
  useState,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Server } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { DRAG_REGION_ATTR, isMac } from "@/lib/platform";
import { queryClient } from "@/lib/query/queryClient";
import { cn } from "@/lib/utils";

/** Backend `remote_bridge::client::Status`. */
export interface RemoteStatus {
  phase:
    | "local"
    | "connecting"
    | "installing"
    | "needsPackages"
    | "replaced"
    | "connected"
    | "reconnecting"
    | "failed";
  host: string;
  message: string | null;
  log: string | null;
  progress: number | null;
  /** An older server is running and could be used as it is. */
  canUseCurrent: boolean;
  askingForFolder: string | null;
}

const STATUS_EVENT = "remote-bridge-status";
const HERE = isMac() ? "this Mac" : "this computer";

const errorText = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

function useRemoteStatus() {
  const [status, setStatus] = useState<RemoteStatus | null>(null);
  useEffect(() => {
    let active = true;
    // Listen first, so that no change falls between the two.
    const listening = listen<RemoteStatus>(STATUS_EVENT, (event) => {
      if (active) setStatus(event.payload);
    });
    void listening
      .then(() => invoke<RemoteStatus>("remote_bridge_status"))
      // A change that arrived in the meantime is newer than this answer.
      .then((current) => active && setStatus((known) => known ?? current))
      .catch((error) => console.error("remote_bridge_status", error));
    return () => {
      active = false;
      void listening.then((stop) => stop());
    };
  }, []);
  return status;
}

/**
 * Everything the user sees of remote mode: the button in the corner, the connect form, the
 * screen shown until the server is ready, and the prompt for a folder on the server.
 */
export function RemoteBridge({
  reload = () => window.location.reload(),
}: {
  reload?: () => void;
}) {
  const status = useRemoteStatus();
  const [open, setOpen] = useState(false);

  // Everything on the page belongs to one machine, so changing machines starts it afresh.
  const change = useCallback(
    async (command: string, args?: Record<string, unknown>) => {
      await (args ? invoke(command, args) : invoke(command));
      reload();
    },
    [reload],
  );
  const leave = () =>
    void change("remote_bridge_disconnect").catch((error) =>
      toast.error(errorText(error)),
    );

  // After an outage the page is kept, with whatever was being typed; only its data is refreshed.
  const phase = status?.phase;
  const previous = useRef(phase);
  useEffect(() => {
    if (previous.current === "reconnecting" && phase === "connected") {
      void queryClient.invalidateQueries();
    }
    previous.current = phase;
  }, [phase]);

  const notice = phase === "connected" ? status?.message : null;
  useEffect(() => {
    if (notice) toast.error(notice);
  }, [notice]);

  if (!status) return null;
  const { host } = status;
  const blocked = [
    "connecting",
    "installing",
    "needsPackages",
    "replaced",
    "failed",
  ].includes(status.phase);

  return (
    <>
      <CornerButton status={status} onClick={() => setOpen(true)} />
      {blocked && <Waiting status={status} onLeave={leave} />}
      {!blocked && open && status.phase === "local" && (
        <ConnectForm
          host={host}
          onConnect={(target) =>
            change("remote_bridge_connect", { host: target })
          }
          onClose={() => setOpen(false)}
        />
      )}
      {!blocked && open && status.phase !== "local" && (
        <Panel title={`Connected to ${host}`} onClose={() => setOpen(false)}>
          <p className="text-body text-fg-2">
            Everything you see and change here is on {host}. It keeps running
            there after you disconnect or quit.
          </p>
          <Actions>
            <Button variant="neutral" onClick={() => setOpen(false)}>
              Close
            </Button>
            <Button onClick={leave}>Disconnect</Button>
          </Actions>
        </Panel>
      )}
      {!blocked && status.askingForFolder !== null && (
        <FolderPrompt
          key={status.askingForFolder}
          host={host}
          start={status.askingForFolder}
        />
      )}
    </>
  );
}

function CornerButton({
  status,
  onClick,
}: {
  status: RemoteStatus;
  onClick: () => void;
}) {
  const { phase, host } = status;
  const label =
    phase === "local"
      ? "Connect to a server"
      : phase === "reconnecting"
        ? `Reconnecting to ${host}…`
        : host;
  return (
    <button
      type="button"
      onClick={onClick}
      aria-label={label}
      title={label}
      className={cn(
        "pointer-events-auto fixed bottom-0 right-0 z-[90] flex h-6 max-w-56 items-center gap-1.5 rounded-ss-md px-2 text-xs transition-colors",
        phase === "local" && "text-fg-3 hover:bg-subtle hover:text-fg-1",
        phase === "reconnecting" && "animate-pulse bg-danger text-white",
        phase !== "local" &&
          phase !== "reconnecting" &&
          "bg-action text-action-fg hover:bg-action-hover",
      )}
    >
      <Server className="h-3 w-3 shrink-0" strokeWidth={2} />
      {phase !== "local" && <span className="truncate">{label}</span>}
    </button>
  );
}

function Waiting({
  status,
  onLeave,
}: {
  status: RemoteStatus;
  onLeave: () => void;
}) {
  const { phase, host, message, log, progress, canUseCurrent } = status;
  const title = {
    needsPackages: `${host} needs some preparation`,
    replaced: `A different version of cc-switch is on ${host}`,
    installing: `Setting up cc-switch on ${host}`,
    failed: `Could not connect to ${host}`,
  }[phase as string];
  const run = (command: string) =>
    void invoke(command).catch((error) => toast.error(errorText(error)));

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={title ?? `Connecting to ${host}`}
      className="pointer-events-auto fixed inset-0 z-[200] flex items-center justify-center bg-background p-8"
      {...DRAG_REGION_ATTR}
    >
      <div className="flex w-full max-w-xl flex-col gap-4">
        <h1 className="text-title text-fg-1">
          {title ?? `Connecting to ${host}…`}
        </h1>
        {phase === "needsPackages" ? (
          <>
            <p className="text-body text-fg-2">
              This needs your password on {host}. It is only necessary once, and
              setup continues by itself afterwards.
            </p>
            <Code>{message}</Code>
          </>
        ) : (
          message && (
            <p className="whitespace-pre-wrap break-words text-body text-fg-2">
              {message}
            </p>
          )
        )}
        {phase === "replaced" && (
          <p className="text-body text-fg-2">
            Another app has installed its version there in place of this
            app&apos;s. You can use that one, or replace it. If you replace it,
            the other app will ask the same question.
          </p>
        )}
        {phase === "installing" && (
          <>
            <div
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={
                progress === null ? undefined : Math.round(progress * 100)
              }
              className="h-1.5 overflow-hidden rounded-full bg-subtle"
            >
              <div
                className={cn(
                  "h-full rounded-full bg-action transition-[width]",
                  progress === null && "animate-pulse",
                )}
                style={{
                  width: `${progress === null ? 100 : progress * 100}%`,
                }}
              />
            </div>
            <p className="text-xs text-fg-3">
              The first time takes a while. It continues on {host} even if you
              quit.
            </p>
          </>
        )}
        {log && <Code>{log}</Code>}
        <Actions>
          <Button variant="neutral" onClick={onLeave}>
            Use {HERE} instead
          </Button>
          {canUseCurrent && (
            <Button
              variant="neutral"
              onClick={() => run("remote_bridge_use_current")}
            >
              Use the current version for now
            </Button>
          )}
          {phase === "needsPackages" && (
            <Button onClick={() => run("remote_bridge_install_packages")}>
              Open terminal
            </Button>
          )}
          {phase === "replaced" && (
            <>
              <Button
                variant="neutral"
                onClick={() => run("remote_bridge_replace")}
              >
                Replace it
              </Button>
              <Button onClick={() => run("remote_bridge_use_current")}>
                Use the server&apos;s version
              </Button>
            </>
          )}
          {phase === "failed" && (
            <Button onClick={() => run("remote_bridge_retry")}>
              Try again
            </Button>
          )}
        </Actions>
      </div>
    </div>
  );
}

function ConnectForm({
  host,
  onConnect,
  onClose,
}: {
  host: string;
  onConnect: (host: string) => Promise<void>;
  onClose: () => void;
}) {
  const [hosts, setHosts] = useState<string[]>([]);
  useEffect(() => {
    void invoke<string[]>("remote_bridge_hosts").then(setHosts, () => {});
  }, []);
  return (
    <Panel title="Connect to a server" onClose={onClose}>
      <p className="text-body text-fg-2">
        cc-switch will then manage that machine instead of {HERE}. It is
        installed there automatically and reconnects when you open the app.
      </p>
      <OneField
        label="Server"
        start={host}
        placeholder="Name from ~/.ssh/config, or user@address"
        suggestions={hosts}
        action="Connect"
        onSubmit={onConnect}
        onCancel={onClose}
      />
    </Panel>
  );
}

function FolderPrompt({ host, start }: { host: string; start: string }) {
  const answer = (path: string | null) =>
    invoke<void>("remote_bridge_answer_path", { path });
  const cancel = () => void answer(null).catch(() => {});
  return (
    <Panel title="Choose a folder" onClose={cancel}>
      <OneField
        label={`Folder on ${host}`}
        start={start}
        placeholder="/home/me/project or ~/project"
        action="Choose"
        onSubmit={answer}
        onCancel={cancel}
      />
    </Panel>
  );
}

function OneField({
  label,
  start,
  placeholder,
  suggestions = [],
  action,
  onSubmit,
  onCancel,
}: {
  label: string;
  start: string;
  placeholder: string;
  suggestions?: string[];
  action: string;
  onSubmit: (value: string) => Promise<void>;
  onCancel: () => void;
}) {
  const [value, setValue] = useState(start);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await onSubmit(value.trim());
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setBusy(false);
    }
  };
  return (
    <form
      onSubmit={(event) => void submit(event)}
      className="flex flex-col gap-3"
    >
      <label className="flex flex-col gap-1.5 text-body text-fg-1">
        {label}
        <Input
          autoFocus
          value={value}
          placeholder={placeholder}
          list="remote-bridge-suggestions"
          aria-invalid={error !== null}
          onChange={(event) => setValue(event.target.value)}
        />
      </label>
      <datalist id="remote-bridge-suggestions">
        {suggestions.map((suggestion) => (
          <option key={suggestion} value={suggestion} />
        ))}
      </datalist>
      {error && (
        <p role="alert" className="break-words text-body text-danger">
          {error}
        </p>
      )}
      <Actions>
        <Button type="button" variant="neutral" onClick={onCancel}>
          Cancel
        </Button>
        <Button type="submit" disabled={busy || !value.trim()}>
          {action}
        </Button>
      </Actions>
    </form>
  );
}

function Panel({
  title,
  onClose,
  children,
}: {
  title: string;
  onClose: () => void;
  children: ReactNode;
}) {
  // On the document and before anything else: the focus may be outside the panel, and the page
  // underneath has its own idea of what Escape does.
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.stopImmediatePropagation();
      close.current();
    };
    document.addEventListener("keydown", onKeyDown, true);
    return () => document.removeEventListener("keydown", onKeyDown, true);
  }, []);
  return (
    <div
      className="pointer-events-auto fixed inset-0 z-[190] flex items-center justify-center bg-black/40 p-8"
      onMouseDown={(event) => event.target === event.currentTarget && onClose()}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={title}
        className="flex w-full max-w-md flex-col gap-4 rounded-xl border border-border bg-surface p-5 shadow-xl"
      >
        <h1 className="text-title text-fg-1">{title}</h1>
        {children}
      </div>
    </div>
  );
}

function Actions({ children }: { children: ReactNode }) {
  return <div className="flex flex-wrap justify-end gap-2">{children}</div>;
}

function Code({ children }: { children: ReactNode }) {
  return (
    <pre className="max-h-60 select-text overflow-auto whitespace-pre-wrap break-words rounded-md bg-subtle p-3 font-mono text-xs text-fg-1">
      {children}
    </pre>
  );
}
