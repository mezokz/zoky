# Command execution

Version 1 lives in commands.json alongside the read-only migration source scenarios.json. The book contains a project name-to-path map and a list of independent graphs. A command has a stable string ID, a display name, trigger patterns, typed fields, a root node ID, positioned blocks, connections, and optional exports. Trigger blocks never execute free text.

## Extending the catalog

Register a stable ID in catalog.rs and add its implementation in actions.rs. The field descriptor syntax is `key:kind:label`, separated by pipes. A trailing question mark on the kind marks an optional field. Each field binding stores a source and value. Literal and catalog bindings carry a value, input bindings reference a parameter name, and output bindings reference `nodeId.field`. Values use their textual representation at the IPC boundary. Booleans are true or false, lists are newline separated, paths are absolute after resolution, and application IDs are installed desktop file paths. The UI builds controls from the catalog. A trigger phrase is only needed for a new built-in shortcut.

The engine snapshots the book and settings for one invocation. It checks the command call graph bottom-up, rejects cycles and checks references against the intersection of outputs available from each incoming path. For error edges, that set excludes the failing node. Foreground programs return code, stdout, stderr and PID. Background programs expose PID only. Each output stream retains up to 64 KiB, draining excess bytes. File reads and HTTP responses are limited to 1 MiB.

Execution follows topological order, preserving sibling order. Each node reached by one or more active edges runs once. Success uses the unnamed edges, a branch activates yes or no, and a failure activates error or ends execution. Repeat invokes another command with a single text input up to 50 times. Calls are limited to 16 levels and the entire run to 1000 action visits. Prompt suspension retains the same future and completed results. Stopping cancels that future. There is no implicit retry or rollback. The latest journal is in memory. Server readiness uses a bounded HTTP GET loop and checks the exit of the last background process.

## Integration contracts

Desktop launch uses the existing desktop helpers, .desktop discovery and GIO. Media control uses playerctl as the MPRIS D-Bus adapter. Window operations require an X11 session and wmctrl or xdotool. Processes receive individual arguments. HTTP GET handles local APIs and remote endpoints. JSON Pointer extraction consumes response text.

The optional browser adapter is a separate executable named `zoky-browser-bridge` on PATH. It must connect to an authorized extension. Neither component is bundled. ZoKy sends one UTF-8 JSON object on stdin, closes stdin and expects a single JSON object on stdout within 30 seconds. Return a nonzero exit status with a diagnostic on stderr for errors. Field and output names come from catalog.rs. For example, a request to find a tab looks like this.

```json
{"version":1,"action":"tab","fields":{"text":"Рабочий проект"}}
```

The expected result is an object such as `{"tab":"42"}`. The selection action returns `{"text":"выделенный текст"}`. Actions without outputs return `{}`. The bridge must enforce tab identity, element timeouts and browser permissions. Ordinary URL launches do not use this bridge.

The optional model can propose a limited set of draft actions or populate a form. Rust checks the returned IDs, allowed choices and value shapes. A draft still goes through the normal save checks and concrete resolution before execution. No inference is performed by the graph runner.
