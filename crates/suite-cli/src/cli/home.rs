use std::path::{Path, PathBuf};
use suite_catalog::Result;

pub(super) fn resolve_suite_home(
    home: &Path,
    variables: &suite_hosts::paths::Environment,
) -> Result<PathBuf> {
    suite_hosts::paths::resolve_suite_home(&suite_hosts::paths::HostEnvironment {
        home,
        variables,
    })?
    .map_err(|refusal| {
        format!(
            "{}. {}",
            refusal.reason,
            suite_hosts::refusal_next_step(refusal.code)
        )
        .into()
    })
}
