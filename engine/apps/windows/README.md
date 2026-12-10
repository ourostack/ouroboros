# Ouro Companion for Windows

`OuroCompanion.Core` and its xUnit tests target portable .NET 8 and run on Ubuntu and Windows. `OuroCompanion.WinUI` is a Windows 11 unpackaged WinUI 3 app using `Ouro.UI.Windows` 0.12.1. That Ouro UI release targets .NET 10; the app therefore targets .NET 10 while the HTTP client, consent guards, composed-tree models, view model, and cross-platform tests remain .NET 8.

The app connects to `http://127.0.0.1:4318` with a bearer token and stores the token in Windows Credential Locker, not application settings. The typed client covers `/v1/health`, `/v1/status`, `/v1/bundle` (optional), `/v1/conversations`, `/v1/conversations/:id/messages`, `/v1/obligations`, `/v1/search` (with fallback to `/v1/actions/search`), `/v1/senses`, `/v1/approvals`, `/v1/approvals/:id/decide`, `/v1/actions/:name`, `/v1/composed-ui/:view`, and the `/v1/events` WebSocket for live streaming and updates. The UI uses Ouro Sidebar, Card, Badge, Button, DescriptionList, ItemGroup, ConversationList, OuroMessage controls, Composer, ConfirmDialog, Table, Switch, Field, TextField, Tabs, and ComposedSurface. Composed calls pass through the `Ouro.Actions` runtime and its companion catalog. Checkpoint decisions must still match the digest shown to the person; composed actions cannot bypass that dedicated flow; bundle migration is person-only.

## Test and build

```powershell
dotnet test .\OuroCompanion.Core.Tests\OuroCompanion.Core.Tests.csproj
dotnet build .\OuroCompanion.WinUI\OuroCompanion.WinUI.csproj
```

Install the .NET 8 SDK to run the portable tests. Building the app requires Windows 11 or a Windows Dev Box with the Windows 10.0.26100 SDK, .NET 10 SDK, and the Microsoft Windows App SDK restore available. The project enables MSIX tooling so the packaged resources for Ouro controls are included; the CI build checks the unpackaged output on `windows-latest`.

The matching loopback Control API route handlers and `WS /v1/events` stream live in [`engine/crates/ouro-daemon/src/control_api.rs`](../../crates/ouro-daemon/src/control_api.rs) (started with `ouro-v2 up`). The portable .NET tests exercise an injected synthetic HTTP handler on Ubuntu and Windows for deterministic CI execution.
