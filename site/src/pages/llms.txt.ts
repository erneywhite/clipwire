import type { APIRoute } from 'astro';
import { strings } from '../i18n/strings';
import { buildVersion, REPO } from '../lib/release';

// llms.txt — короткая выжимка о проекте для ИИ-ассистентов (llmstxt.org).
// Собирается из тех же текстов, что и страница, чтобы не расходиться с ней.
export const GET: APIRoute = ({ site }) => {
  const t = strings.en;
  const v = buildVersion();
  const gh = `https://github.com/${REPO}`;
  const md = `# Clipwire

> ${t.description}

Clipwire is a free, open-source (AGPL-3.0) shared clipboard for desktop computers. Copy on one computer, paste on another. Latest version: ${v}.

- Platforms: Windows (x64); macOS 13 Ventura or newer, Apple Silicon and Intel; Linux x86-64 on X11 and Wayland (GNOME, KDE Plasma, Sway, Hyprland). No phone apps.
- Syncs plain and formatted text (HTML, RTF), images, files and folders.
- End-to-end encrypted: the group key lives only on the devices, the server sees ciphertext.
- Self-hosted server: one Docker container (ghcr.io/erneywhite/clipwire-server) with a built-in iroh relay. Devices on the same network connect directly (P2P).
- File storage: server disk, S3-compatible storage or SFTP.
- Works without a server as a local, encrypted clipboard history with retention up to "forever".
- Paste window next to the mouse cursor with search, pins, previews and an image editor.
- Notes (since 0.13.0): a tab in the paste window with tasks, light Markdown and copied text, shared by all devices in the group. Encrypted with the group key; work offline and without a server; syncing needs server 0.13.0 or newer (protocol clipwire/14). Notes can be sorted into folders. A note can be detached into a small window on top of the others. AI tools cannot see notes.
- Files, folders and pictures in notes (since 0.15.0): pictures download to the other devices by themselves, files with a Download button. The note keeps its own encrypted copy without expiry. Needs server 0.15.0 or newer (protocol clipwire/15).
- Dates and reminders in notes: a date is written in words inside a task ("tomorrow at 6pm", "every monday at 9"; English and Russian), tasks can repeat daily, weekly, monthly or yearly. A reminder window or a system notification appears on the devices when the time comes, with Done and Snooze in the window. Clipwire has to be running.
- Exclusions by file extension, name, mask or size; honours .gitignore in copied folders; password managers excluded by default.
- Can import history from Paste (macOS).
- AI tools over MCP (since 0.10.0): Claude Code, Codex, Cursor, Claude Desktop, VS Code and other MCP clients can search the clipboard history and, if the user allows, save text to it. Off by default; the user chooses entry kinds and how many days of history the AI sees; entries that look like passwords and keys are hidden; new clients and clipboard writes need the user's consent; every request goes to an access log. The MCP server is the Clipwire executable itself started with --mcp.
- Alternative to Apple Universal Clipboard and Paste that works across Windows, macOS and Linux.

## Links

- [Website](${site ? new URL('/', site).href : gh})
- [Source code and documentation](${gh}): README with setup instructions
- [Latest release downloads](${gh}/releases/latest)
- [Self-hosted server setup](${gh}#self-hosted-server)
- [Support the author on Ko-fi](https://ko-fi.com/erneywhite)

## FAQ

${t.faq.items.map((f) => `### ${f.q}\n\n${f.a}`).join('\n\n')}
`;
  return new Response(md, { headers: { 'Content-Type': 'text/plain; charset=utf-8' } });
};
