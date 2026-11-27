# アーキテクチャ

This is a generated file. Do not edit it by hand. `crates/polaris-core/tests/architecture.rs`が実際のsourceから作り直し、この文書と突き合わせる。ずれたら試験が落ちる。更新するには:

```
UPDATE_ARCHITECTURE=1 cargo test -p polaris-core --test architecture
```

この文書は2つを載せる。crateの依存関係と、外部との接続点である。要求の組み立て順は`docs/context-efficiency.md`、fileごとの一覧は`docs/filemap.md`にある。

## crateの依存

```mermaid
graph TD
  auth --> http
  cli --> memory
  cli --> auth
  cli --> core
  cli --> envkit
  cli --> mcp
  cli --> provider
  cli --> sandbox
  cli --> skills
  cli --> tools
  cli --> tui
  core --> auth
  core --> http
  core --> envkit
  core --> desktop-protocol
  core --> provider
  core --> memory
  core --> mcp
  core --> sandbox
  core --> skills
  core --> tools
  desktop-service --> auth
  desktop-service --> tools
  desktop-service --> sandbox
  desktop-service --> mcp
  desktop-service --> skills
  desktop-service --> core
  desktop-service --> provider
  desktop-service --> desktop-protocol
  envkit --> http
  envkit --> sandbox
  mcp --> tools
  mcp --> auth
  mcp --> sandbox
  provider --> tools
  provider --> http
  tools --> auth
  tools --> sandbox
  tools --> skills
  tui --> memory
  tui --> auth
  tui --> core
  tui --> mcp
  tui --> provider
  tui --> sandbox
  tui --> skills
  tui --> tools
```

crate 14件、依存 47件。名前の`polaris-`は省いた。開発用の依存は、製品の組み立てを表さないため含めない。

## 外部との接続点

列挙するのは、外部へデータが出るか、processが動くか、利用者の木が変わる箇所である。試験とexampleは除く。境界そのものを実装しているfileは、呼び出し側を埋もれさせないため一度だけ名前を挙げる。

### モデルへの送信

外部へデータが出る。費用が発生する。

実装: `crates/polaris-provider/src/lib.rs`、`crates/polaris-provider/src/openai.rs`、`crates/polaris-provider/src/codex.rs`、`crates/polaris-provider/src/role.rs`、`crates/polaris-provider/src/local_inference.rs`

呼び出し側 31件。

- `crates/polaris-cli/src/agents_wrap.rs:38`
- `crates/polaris-core/src/agent.rs:1950`
- `crates/polaris-core/src/agent.rs:1992`
- `crates/polaris-core/src/agent.rs:1995`
- `crates/polaris-core/src/agent/skill_catalog.rs:45`
- `crates/polaris-core/src/audit/arbitration.rs:76`
- `crates/polaris-core/src/audit/arbitration.rs:77`
- `crates/polaris-core/src/audit/arbitration.rs:80`
- `crates/polaris-core/src/audit/arbitration.rs:197`
- `crates/polaris-core/src/audit/arbitration.rs:200`
- `crates/polaris-core/src/compaction.rs:280`
- `crates/polaris-core/src/decision_policy.rs:60`
- `crates/polaris-core/src/local_execution.rs:162`
- `crates/polaris-core/src/mcp/preselection.rs:346`
- `crates/polaris-core/src/session_switch.rs:287`
- `crates/polaris-core/src/session_switch.rs:393`
- `crates/polaris-core/src/strict_provider.rs:78`
- `crates/polaris-core/src/tier.rs:160`
- `crates/polaris-core/src/tier.rs:163`
- `crates/polaris-core/src/tier.rs:168`
- `crates/polaris-core/src/tier.rs:171`
- `crates/polaris-core/src/tier.rs:178`
- `crates/polaris-core/src/tier/chat.rs:59`
- `crates/polaris-core/src/turn_memory.rs:907`
- `crates/polaris-tui/src/mcp_commands/operations.rs:205`
- `crates/polaris-tui/src/mcp_commands/operations.rs:212`
- `crates/polaris-tui/src/mcp_commands/operations.rs:419`
- `crates/polaris-tui/src/mcp_commands/operations.rs:515`
- `crates/polaris-tui/src/mcp_commands/secret.rs:169`
- `crates/polaris-tui/src/mcp_commands/secret.rs:227`
- `crates/polaris-tui/src/mcp_commands/secret.rs:249`

### HTTP

外部へ要求が出る。

実装: `crates/polaris-http/src/lib.rs`、`crates/polaris-http/src/artifact.rs`

呼び出し側 36件。

- `crates/polaris-auth/src/quota/usage.rs:172`
- `crates/polaris-auth/src/quota/usage.rs:176`
- `crates/polaris-auth/src/token.rs:216`
- `crates/polaris-core/src/managed_decision/native/download.rs:101`
- `crates/polaris-http/src/distrust.rs:174`
- `crates/polaris-http/src/distrust.rs:178`
- `crates/polaris-provider/src/codex.rs:283`
- `crates/polaris-provider/src/codex.rs:697`
- `crates/polaris-provider/src/codex.rs:701`
- `crates/polaris-provider/src/codex_metrics.rs:141`
- `crates/polaris-provider/src/decision/jev.rs:33`
- `crates/polaris-provider/src/decision/jev.rs:71`
- `crates/polaris-provider/src/decision/jev.rs:239`
- `crates/polaris-provider/src/decision/system_one.rs:22`
- `crates/polaris-provider/src/decision/system_one.rs:46`
- `crates/polaris-provider/src/decision/system_one.rs:87`
- `crates/polaris-provider/src/decision/system_one.rs:94`
- `crates/polaris-provider/src/decision/system_one.rs:122`
- `crates/polaris-provider/src/decision/system_one.rs:123`
- `crates/polaris-provider/src/decision/system_one.rs:145`
- `crates/polaris-provider/src/decision/system_one.rs:146`
- `crates/polaris-provider/src/decision/system_one.rs:217`
- `crates/polaris-provider/src/decision/system_one.rs:218`
- `crates/polaris-provider/src/lib.rs:105`
- `crates/polaris-provider/src/lib.rs:625`
- `crates/polaris-provider/src/local.rs:6`
- `crates/polaris-provider/src/local.rs:273`
- `crates/polaris-provider/src/local.rs:484`
- `crates/polaris-provider/src/model_memory.rs:5`
- `crates/polaris-provider/src/openai.rs:86`
- `crates/polaris-provider/src/openai.rs:145`
- `crates/polaris-provider/src/openai.rs:147`
- `crates/polaris-provider/src/turn_affinity.rs:15`
- `crates/polaris-tui/src/tool_memory.rs:880`
- `crates/polaris-tui/src/tool_memory.rs:915`
- `crates/polaris-tui/src/tool_memory.rs:917`

### 隔離実行

processが動く。

実装: `crates/polaris-sandbox/src/lib.rs`、`crates/polaris-sandbox/src/controlled.rs`

呼び出し側 49件。

- `crates/polaris-cli/src/main.rs:2749`
- `crates/polaris-cli/src/main.rs:2805`
- `crates/polaris-cli/src/main.rs:2809`
- `crates/polaris-cli/src/main.rs:4462`
- `crates/polaris-cli/src/main.rs:4473`
- `crates/polaris-core/src/desktop_execution.rs:5`
- `crates/polaris-core/src/environment/native.rs:246`
- `crates/polaris-core/src/execution_owner.rs:442`
- `crates/polaris-core/src/sandbox_command.rs:322`
- `crates/polaris-core/src/verification/checkpoint.rs:786`
- `crates/polaris-envkit/src/process.rs:245`
- `crates/polaris-sandbox/src/broker.rs:490`
- `crates/polaris-sandbox/src/child_fds.rs:241`
- `crates/polaris-sandbox/src/child_fds.rs:253`
- `crates/polaris-sandbox/src/child_fds.rs:340`
- `crates/polaris-sandbox/src/child_fds.rs:353`
- `crates/polaris-sandbox/src/confine.rs:78`
- `crates/polaris-sandbox/src/confine.rs:86`
- `crates/polaris-sandbox/src/confine.rs:93`
- `crates/polaris-sandbox/src/confine.rs:199`
- `crates/polaris-sandbox/src/confine.rs:205`
- `crates/polaris-sandbox/src/confine.rs:209`
- `crates/polaris-sandbox/src/confine.rs:225`
- `crates/polaris-sandbox/src/confine.rs:462`
- `crates/polaris-sandbox/src/confine.rs:466`
- `crates/polaris-sandbox/src/confine.rs:590`
- `crates/polaris-sandbox/src/confine.rs:606`
- `crates/polaris-sandbox/src/confine.rs:629`
- `crates/polaris-sandbox/src/confine.rs:633`
- `crates/polaris-sandbox/src/confine.rs:713`
- `crates/polaris-sandbox/src/confine.rs:737`
- `crates/polaris-sandbox/src/confine.rs:767`
- `crates/polaris-sandbox/src/confine.rs:802`
- `crates/polaris-sandbox/src/confine.rs:824`
- `crates/polaris-sandbox/src/confine.rs:845`
- `crates/polaris-sandbox/src/confine.rs:867`
- `crates/polaris-sandbox/src/confine.rs:894`
- `crates/polaris-sandbox/src/confine.rs:912`
- `crates/polaris-sandbox/src/confine.rs:940`
- `crates/polaris-sandbox/src/confine.rs:952`
- `crates/polaris-sandbox/src/confine.rs:975`
- `crates/polaris-sandbox/src/confine.rs:999`
- `crates/polaris-sandbox/src/confine.rs:1120`
- `crates/polaris-sandbox/src/confine.rs:1144`
- `crates/polaris-tools/src/bash.rs:10`
- `crates/polaris-tools/src/bash.rs:20`
- `crates/polaris-tools/src/bash.rs:29`
- `crates/polaris-tools/src/write.rs:10`
- `crates/polaris-tools/src/write.rs:40`

### process起動

残留・port占有・回収漏れ。

呼び出し側 42件。

- `crates/polaris-auth/src/accounts/directory.rs:1352`
- `crates/polaris-auth/src/accounts/directory.rs:1405`
- `crates/polaris-auth/src/accounts/directory.rs:1416`
- `crates/polaris-auth/src/git_credentials.rs:857`
- `crates/polaris-auth/src/login.rs:209`
- `crates/polaris-cli/src/account.rs:492`
- `crates/polaris-cli/src/decided.rs:112`
- `crates/polaris-cli/src/main.rs:950`
- `crates/polaris-cli/src/provider_startup.rs:383`
- `crates/polaris-core/src/computer/macos.rs:45`
- `crates/polaris-core/src/conversation_memory/strict_history.rs:1124`
- `crates/polaris-core/src/llama_server.rs:114`
- `crates/polaris-core/src/managed_runtime.rs:180`
- `crates/polaris-core/src/managed_runtime.rs:222`
- `crates/polaris-core/src/management_effect/account_change.rs:335`
- `crates/polaris-core/src/mcp/setup/launcher.rs:386`
- `crates/polaris-core/src/mcp/setup/launcher.rs:509`
- `crates/polaris-core/src/project_git.rs:61`
- `crates/polaris-core/src/project_git/windows.rs:142`
- `crates/polaris-core/src/sync/repository.rs:50`
- `crates/polaris-core/src/translation.rs:772`
- `crates/polaris-provider/src/decision/semif.rs:121`
- `crates/polaris-sandbox/src/child_fds.rs:217`
- `crates/polaris-sandbox/src/child_fds.rs:316`
- `crates/polaris-sandbox/src/child_fds.rs:383`
- `crates/polaris-sandbox/src/child_fds.rs:437`
- `crates/polaris-sandbox/src/child_fds.rs:452`
- `crates/polaris-sandbox/src/child_fds.rs:466`
- `crates/polaris-sandbox/src/child_fds.rs:496`
- `crates/polaris-sandbox/src/confine.rs:261`
- `crates/polaris-sandbox/src/confine.rs:312`
- `crates/polaris-sandbox/src/confine.rs:481`
- `crates/polaris-sandbox/src/confine.rs:518`
- `crates/polaris-sandbox/src/confine.rs:646`
- `crates/polaris-sandbox/src/confine.rs:1014`
- `crates/polaris-sandbox/src/confine.rs:1052`
- `crates/polaris-sandbox/src/confine.rs:1088`
- `crates/polaris-tui/src/account.rs:239`
- `crates/polaris-tui/src/account.rs:437`
- `crates/polaris-tui/src/account.rs:583`
- `crates/polaris-tui/src/clipboard.rs:184`
- `crates/polaris-tui/src/file_reveal.rs:236`

### gitの呼出し

利用者のrepositoryが変わる。

呼び出し側 15件。

- `crates/polaris-cli/src/handoff.rs:10`
- `crates/polaris-cli/src/handoff.rs:51`
- `crates/polaris-cli/src/handoff.rs:78`
- `crates/polaris-cli/src/setting.rs:97`
- `crates/polaris-core/src/management_effect/workspace_change.rs:57`
- `crates/polaris-core/src/project_git.rs:16`
- `crates/polaris-core/src/project_git.rs:51`
- `crates/polaris-core/src/project_git/windows.rs:132`
- `crates/polaris-core/src/recipe/git.rs:9`
- `crates/polaris-core/src/recipe/git.rs:72`
- `crates/polaris-core/src/sync/repository.rs:49`
- `crates/polaris-core/src/sync/repository.rs:50`
- `crates/polaris-core/src/sync/repository/c10.rs:1551`
- `crates/polaris-desktop-service/src/workspace_view.rs:470`
- `crates/polaris-tui/src/lib.rs:11018`
