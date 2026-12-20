use std::ffi::OsStr;

/// Returns the line `kiteframe-harness --version` prints, or `None` for any
/// other argument list, including `--version` with extra arguments.
pub fn standalone_version<I, S>(arguments: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut arguments = arguments.into_iter();
    let _program = arguments.next()?;
    match (arguments.next(), arguments.next()) {
        (Some(argument), None) if argument.as_ref() == OsStr::new("--version") => {
            Some(format!("kiteframe-harness {}", crate::VERSION))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_version_flag_reports_the_harness_package_version() {
        let arguments = ["kiteframe-harness", "--version"];

        assert_eq!(
            standalone_version(arguments.iter().copied()),
            Some(format!("kiteframe-harness {}", crate::VERSION))
        );
        assert_eq!(standalone_version(["kiteframe-harness"].into_iter()), None);
    }
}
