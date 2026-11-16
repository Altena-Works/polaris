//! Windows AGENTS scopes, retained by full native directory identity.
use super::{
    combine, extract_always_on,
    windows_io::{Source, denied},
    wrap,
};
use polaris_auth::protection::ProtectedPathsSnapshot;
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct AgentsRefresh {
    global: Option<Source>,
    project: Source,
    wraps: Option<PathBuf>,
}
impl AgentsRefresh {
    pub fn new(global_agents: Option<&Path>, project_root: &Path) -> io::Result<Self> {
        if global_agents
            .is_some_and(|path| path.file_name() != Some(std::ffi::OsStr::new("AGENTS.md")))
        {
            return Err(denied());
        }
        Ok(Self {
            global: global_agents.map(Source::new).transpose()?,
            project: Source::new(&project_root.join("AGENTS.md"))?,
            wraps: None,
        })
    }
    pub fn from_home(project_root: &Path) -> io::Result<Self> {
        let home = polaris_auth::protection::trusted_home().map_err(|_| denied())?;
        Self::new(Some(&home.join(".polaris").join("AGENTS.md")), project_root)
    }
    pub fn with_wraps(mut self, home: PathBuf) -> Self {
        self.wraps = Some(home);
        self
    }
    pub fn wrap_paths(&self) -> Option<(PathBuf, PathBuf)> {
        let home = self.wraps.as_ref()?;
        Some((
            wrap::global_path(home),
            wrap::project_path(home, self.project.path.parent()?),
        ))
    }
    pub fn read_sources(&self) -> io::Result<(String, String)> {
        self.read_raw_parts(true, true)
    }
    /// Diagnostics use the same native observations as request assembly.
    pub fn reach(&self) -> io::Result<Vec<super::Reach>> {
        let (global, project) = self.read_sources()?;
        let mut reached = Vec::new();
        if let Some(source) = &self.global
            && !global.is_empty()
        {
            let capped = super::cap(&global, super::CONSTITUTION_LIMIT);
            reached.push(super::reach_of(source.path.clone(), &global, Some(&capped)));
        }
        if !project.is_empty() {
            let capped = super::cap(&project, super::CONSTITUTION_LIMIT);
            reached.push(super::reach_of(
                self.project.path.clone(),
                &project,
                Some(&capped),
            ));
        }
        Ok(reached)
    }
    pub fn read(&self) -> io::Result<String> {
        self.read_parts(true, true).map(|(g, p)| combine(&g, &p))
    }
    pub fn read_global(&self) -> io::Result<String> {
        self.read_parts(true, false).map(|(g, _)| g)
    }
    pub fn read_project(&self) -> io::Result<String> {
        self.read_parts(false, true).map(|(_, p)| p)
    }
    fn read_parts(&self, global: bool, project: bool) -> io::Result<(String, String)> {
        let (g, p) = self.read_raw_parts(global, project)?;
        let Some((gw, pw)) = self.wrap_paths() else {
            return Ok((g, p));
        };
        Ok((
            wrap::lookup(&g, &gw).unwrap_or(g),
            wrap::lookup(&p, &pw).unwrap_or(p),
        ))
    }
    fn read_raw_parts(&self, global: bool, project: bool) -> io::Result<(String, String)> {
        polaris_auth::protection::with_protected_paths(|protection| {
            self.read_with(protection, global, project, || {})
        })
        .map_err(|_| denied())?
    }
    fn read_with(
        &self,
        protection: &ProtectedPathsSnapshot,
        global: bool,
        project: bool,
        after_reads: impl FnOnce(),
    ) -> io::Result<(String, String)> {
        let g = if global {
            self.global
                .as_ref()
                .map(|s| s.read(protection, 256 * 1024))
                .transpose()?
        } else {
            None
        };
        let p = if project {
            Some(self.project.read(protection, 256 * 1024)?)
        } else {
            None
        };
        after_reads();
        if let Some(g) = &g {
            g.verify()?;
        }
        if let Some(p) = &p {
            p.verify()?;
        }
        Ok((
            g.as_ref()
                .map(|s| extract_always_on(&s.body))
                .unwrap_or_default(),
            p.as_ref()
                .map(|s| extract_always_on(&s.body))
                .unwrap_or_default(),
        ))
    }
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
