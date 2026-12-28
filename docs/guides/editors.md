# AgentOS in your editor

`agentos acp` makes AgentOS the agent of an editor that speaks the
[Agent Client Protocol](https://agentclientprotocol.com). The editor starts it; you never run it yourself.

## Set up

1. Install `agentos` (see the [README](../../README.md#install)) and find its full path with `which agentos`.
2. Choose where the answers come from, once: `agentos acp --setup`. It writes
   `~/.config/agentos/agentos.jsonc`. When you already have a configuration, it only checks it.
3. Add AgentOS to the editor.

**Zed**, in `~/.config/zed/settings.json` (command palette: `zed: open settings file`):

```json
{
  "agent_servers": {
    "AgentOS": {
      "type": "custom",
      "command": "/Users/you/.cargo/bin/agentos",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

Open the agent panel, press `+` and choose AgentOS.

**JetBrains IDEs**, in `~/.jetbrains/acp.json` (AI Chat, agent menu, Add Custom Agent):

```json
{
  "agent_servers": {
    "AgentOS": {
      "command": "/Users/you/.cargo/bin/agentos",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

An editor started from the Dock may not have the variables of your shell. If the agent says that an API key is
not set, put the variable into `env`.

## Use

| You want to | Do this |
|---|---|
| Give it a file | Mention it with `@`, or drop it in. Unsaved text counts. |
| Give it a picture | Paste it. The model must be able to see. |
| Decide what runs without asking | Mode menu, see below |
| Use another model | Model menu. It lists the models of your configured providers. |
| Take back its last file changes | `/undo`. Changes made by commands are not covered. |
| See the connected tool servers | `/mcp` |
| Use a skill | `/` and the name of the skill |

| Mode | What it does |
|---|---|
| Default | Asks before changes and commands. Commands that only read run at once. |
| Accept edits | Changes ordinary project files without asking, asks before commands |
| Plan | Only reads. Nothing is changed, whatever the configuration allows. |
| Auto | Runs clearly safe calls and asks about the rest. Only there when [auto mode](configuration.md) is on. |

"Always allow" in a question holds for this session only and says what it covers. A dangerous command always
asks.

Conversations are kept in `.agentos/` of the project, as those of `agentos run`. If the project is a git
repository, add `.agentos/` to its `.gitignore`.

## When something is wrong

| You see | Reason |
|---|---|
| "Authentication required: no model provider is set up" | Run `agentos acp --setup` |
| "Authentication required: the environment variable ... is not set" | The editor does not have your shell's variables: set it in `env` |
| "This conversation is not saved" | The session store is off or cannot be opened. The log says why. |
| A tool server is not connected | `/mcp` says why |

The log is in Zed under `dev: open acp logs`. For more of it, set `"RUST_LOG": "info"` in `env`.
