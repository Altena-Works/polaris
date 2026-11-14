//! Dedicated bounded read/apply protocol. No provider/account/TUI dispatcher.
use polaris_sandbox::{
    Mutation, SandboxMode,
    windows::helper::{HelperAdmission, HelperContext, HelperToken},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub const REQUEST_LIMIT: usize = 1024 * 1024;
pub const REPLY_LIMIT: usize = 256 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Operation {
    Read {
        path: PathBuf,
        offset: usize,
        limit: usize,
    },
    Write {
        path: PathBuf,
        content: String,
    },
    Edit {
        path: PathBuf,
        old: String,
        new: String,
    },
}
impl Operation {
    fn path(&self) -> &Path {
        match self {
            Self::Read { path, .. } | Self::Write { path, .. } | Self::Edit { path, .. } => path,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    pub id: String,
    pub context: HelperContext,
    pub operation: Operation,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "text",
    rename_all = "kebab-case",
    deny_unknown_fields
)]
pub enum Outcome {
    Text(String),
    RequestError(String),
    Refused,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub version: u32,
    pub id: String,
    pub outcome: Outcome,
}
fn invalid() -> io::Error {
    io::Error::other("windows_helper_protocol_refused")
}
fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn decode_request(input: impl Read) -> io::Result<Request> {
    let mut bytes = Vec::new();
    input
        .take(REQUEST_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > REQUEST_LIMIT {
        return Err(invalid());
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if request.version != 1 || !valid_id(&request.id) {
        return Err(invalid());
    }
    polaris_auth::protection::validate_windows_absolute_path(request.operation.path())
        .map_err(|_| invalid())?;
    Ok(request)
}
pub fn encode_request(request: &Request) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(request).map_err(|_| invalid())?;
    if bytes.len() > REQUEST_LIMIT {
        return Err(invalid());
    }
    decode_request(bytes.as_slice())?;
    Ok(bytes)
}
pub fn decode_reply(bytes: &[u8], request: &Request) -> io::Result<Reply> {
    if request.version != 1 || !valid_id(&request.id) {
        return Err(invalid());
    }
    if bytes.len() > REPLY_LIMIT {
        return Err(invalid());
    }
    let reply: Reply = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if reply.version != 1 || reply.id != request.id {
        return Err(invalid());
    }
    Ok(reply)
}
fn read_error(error: crate::ToolError) -> Outcome {
    match error {
        crate::ToolError::PathDenied(_) => Outcome::Refused,
        crate::ToolError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied => Outcome::Refused,
        _ => Outcome::RequestError("The read request could not be completed.".into()),
    }
}
fn apply(admission: &HelperAdmission, operation: &Operation) -> Outcome {
    if admission.verify().is_err() {
        return Outcome::Refused;
    }
    match operation {
        Operation::Read {
            path,
            offset,
            limit,
        } => match crate::read::read_isolated(
            path,
            *offset,
            *limit,
            crate::isolated_read::OUTPUT_BUDGET,
        ) {
            Ok(text) => Outcome::Text(text),
            Err(error) => read_error(error),
        },
        Operation::Write { .. } | Operation::Edit { .. }
            if admission.mode() == SandboxMode::ReadOnly =>
        {
            Outcome::Refused
        }
        Operation::Write { path, content } => mutation(&Mutation::Write {
            path: path.clone(),
            content: content.clone(),
        }),
        Operation::Edit { path, old, new } => {
            let body = match crate::isolated_read::bounded_text(path, crate::read::MAX_READ_BYTES) {
                Ok(body) => body,
                Err(error) => return read_error(error),
            };
            match polaris_sandbox::helper::edit_loaded(path, &body, old, new) {
                Ok(write) => match mutation(&write) {
                    Outcome::Text(_) => {
                        Outcome::Text(format!("replaced 1 occurrence in {}", path.display()))
                    }
                    other => other,
                },
                Err(polaris_sandbox::helper::ApplyError::Request(message)) => {
                    Outcome::RequestError(message)
                }
                Err(polaris_sandbox::helper::ApplyError::Refused(_)) => Outcome::Refused,
            }
        }
    }
}
fn mutation(value: &Mutation) -> Outcome {
    match polaris_sandbox::helper::apply(value) {
        Ok(text) => Outcome::Text(text),
        Err(polaris_sandbox::helper::ApplyError::Request(text)) => Outcome::RequestError(text),
        Err(polaris_sandbox::helper::ApplyError::Refused(_)) => Outcome::Refused,
    }
}
/// Normal-token default entry refuses before stdin or authentication access.
/// Only explicit full access enters the actual host kernel. AppContainer entry
/// never opens host home; its native root/profile/image checks remain mandatory.
pub fn serve_current(
    explicit_full_access: bool,
    input: impl Read,
    mut output: impl Write,
) -> io::Result<()> {
    let token = HelperToken::current(explicit_full_access)?;
    let entry = if token.requires_host_entry() {
        Some(
            crate::entry_kernel::WindowsLegacyEntryKernel::enter_current()
                .map_err(|_| invalid())?,
        )
    } else {
        None
    };
    let request = decode_request(input)?;
    let admission = token.admit(&request.context)?;
    if let Some(entry) = &entry {
        entry.verify().map_err(|_| invalid())?;
    }
    let outcome = apply(&admission, &request.operation);
    admission.verify()?;
    if let Some(entry) = &entry {
        entry.verify().map_err(|_| invalid())?;
    }
    let bytes = serde_json::to_vec(&Reply {
        version: 1,
        id: request.id,
        outcome,
    })
    .map_err(|_| invalid())?;
    if bytes.len() > REPLY_LIMIT {
        return Err(invalid());
    }
    output.write_all(&bytes)?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use polaris_sandbox::windows::helper::HelperImage;
    fn fixture() -> tempfile::TempDir {
        tempfile::tempdir_in(
            std::env::var_os("POLARIS_WINDOWS_HELPER_TEST_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
        )
        .unwrap()
    }
    fn request(root: &Path) -> Request {
        let image = HelperImage::inspect(&std::env::current_exe().unwrap()).unwrap();
        Request {
            version: 1,
            id: "a".repeat(32),
            context: HelperContext::for_full_access(root, &image).unwrap(),
            operation: Operation::Read {
                path: root.join("source.txt"),
                offset: 0,
                limit: 10,
            },
        }
    }
    #[test]
    #[ignore = "Explicit normal-token native runner"]
    fn windows_helper_normal_unit_default_token_refuses_before_input_is_read() {
        struct NeverRead;
        impl Read for NeverRead {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("stdin read before token admission")
            }
        }
        assert!(serve_current(false, NeverRead, Vec::new()).is_err());
    }
    #[test]
    fn windows_helper_unit_protocol_rejects_unknown_version_fields_and_unbounded_input() {
        let temp = fixture();
        let good = request(temp.path());
        let bytes = encode_request(&good).unwrap();
        decode_request(bytes.as_slice()).unwrap();
        let mut value = serde_json::to_value(&good).unwrap();
        value["approved"] = serde_json::json!(true);
        assert!(decode_request(serde_json::to_vec(&value).unwrap().as_slice()).is_err());
        let mut bad = good.clone();
        bad.version = 2;
        assert!(encode_request(&bad).is_err());
        bad = good.clone();
        bad.id = "yes".into();
        assert!(encode_request(&bad).is_err());
        assert!(decode_request(vec![b' '; REQUEST_LIMIT + 1].as_slice()).is_err());
        let mut bad = good;
        bad.operation = Operation::Write {
            path: temp.path().join("s.txt:stream"),
            content: "x".into(),
        };
        assert!(encode_request(&bad).is_err());
    }
    #[test]
    fn windows_helper_unit_reply_requires_same_request_and_bound() {
        let temp = fixture();
        let request = request(temp.path());
        let reply = Reply {
            version: 1,
            id: request.id.clone(),
            outcome: Outcome::Text("日本語".into()),
        };
        let bytes = serde_json::to_vec(&reply).unwrap();
        assert_eq!(
            decode_reply(&bytes, &request).unwrap().outcome,
            Outcome::Text("日本語".into())
        );
        let mut bad = reply;
        bad.id = "b".repeat(32);
        assert!(decode_reply(&serde_json::to_vec(&bad).unwrap(), &request).is_err());
        assert!(decode_reply(&vec![b' '; REPLY_LIMIT + 1], &request).is_err());
    }
    #[test]
    #[ignore = "Explicit normal-token native runner"]
    fn windows_helper_normal_unit_bounded_apply_read_edit_on_disposable_root() {
        let temp = fixture();
        let request = request(temp.path());
        let admission = HelperToken::current(true)
            .unwrap()
            .admit(&request.context)
            .unwrap();
        let path = temp.path().join("source.txt");
        assert!(matches!(
            apply(
                &admission,
                &Operation::Write {
                    path: path.clone(),
                    content: "日本語\n".into()
                }
            ),
            Outcome::Text(_)
        ));
        assert!(
            matches!(apply(&admission,&request.operation),Outcome::Text(text) if text.contains("日本語"))
        );
        assert!(matches!(
            apply(
                &admission,
                &Operation::Edit {
                    path: path.clone(),
                    old: "日本語".into(),
                    new: "変更".into()
                }
            ),
            Outcome::Text(_)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "変更\n");
        assert!(matches!(
            apply(
                &admission,
                &Operation::Edit {
                    path,
                    old: "absent".into(),
                    new: "bad".into()
                }
            ),
            Outcome::RequestError(_)
        ));
    }

    #[test]
    #[ignore = "Explicit AppContainer-token native runner"]
    fn windows_helper_app_unit_full_access_refuses_before_input_or_auth() {
        let _token = HelperToken::current(false).expect("Actual AppContainer token required");
        struct NeverRead;
        impl Read for NeverRead {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("input read for forged full access")
            }
        }
        assert!(serve_current(true, NeverRead, Vec::new()).is_err());
        println!("ACTUAL_APP_CONTAINER_TOKEN=1");
    }

    #[test]
    #[ignore = "Requires the freshly built dedicated helper and normal native entry metadata access"]
    fn windows_helper_live_product_full_entry_fixture_io() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let temp = fixture();
        let binary = PathBuf::from(
            std::env::var_os("POLARIS_WINDOWS_HELPER_BINARY")
                .expect("frozen helper binary required"),
        );
        let image = HelperImage::inspect(&binary).unwrap();
        let context = HelperContext::for_full_access(temp.path(), &image).unwrap();
        let mut direct = Command::new(&binary);
        direct.arg("--serve").creation_flags(0x08000000);
        let output = direct.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        let path = temp.path().join("source.txt");
        let invoke = |request: &Request| {
            let mut child = Command::new(&binary)
                .arg("--serve-full-access")
                .creation_flags(0x08000000)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&encode_request(request).unwrap())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            decode_reply(&output.stdout, request).unwrap().outcome
        };
        let mut request = Request {
            version: 1,
            id: "a".repeat(32),
            context,
            operation: Operation::Write {
                path: path.clone(),
                content: "日本語\n".into(),
            },
        };
        assert!(matches!(invoke(&request), Outcome::Text(_)));
        request.operation = Operation::Read {
            path: path.clone(),
            offset: 0,
            limit: 10,
        };
        assert!(matches!(invoke(&request),Outcome::Text(text) if text.contains("日本語")));
        request.operation = Operation::Edit {
            path: path.clone(),
            old: "日本語".into(),
            new: "変更".into(),
        };
        assert!(matches!(invoke(&request), Outcome::Text(_)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "変更\n");
        request.context.image.sha256[0] ^= 1;
        request.operation = Operation::Write {
            path: path.clone(),
            content: "BAD".into(),
        };
        let mut child = Command::new(&binary)
            .arg("--serve-full-access")
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&encode_request(&request).unwrap())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "変更\n");
    }
}
