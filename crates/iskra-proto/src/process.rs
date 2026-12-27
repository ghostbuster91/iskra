//! What `/proc` says about a process: enough to tell which one an agent's hook belongs to, and
//! whether that one is still there (ADR-0037).

/// The fields of `/proc/<pid>/stat` used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessStat {
    pub parent: u32,
    pub group: u32,
    /// Id of its session, which is the pid of the process that started the session.
    pub session: u32,
    /// Its controlling terminal; 0 when it has none.
    pub terminal: i32,
    /// When it started, in clock ticks since boot. With the pid it names one process for good.
    pub started: u64,
}

impl ProcessStat {
    /// `None` when there is no such process, or only its exit status is left.
    pub fn of(pid: u32) -> Option<Self> {
        Self::parse(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    fn parse(stat: &str) -> Option<Self> {
        // The name comes second, in parentheses, and may hold any character, `)` included.
        let (_, rest) = stat.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
        if matches!(*fields.first()?, "Z" | "X" | "x") {
            return None;
        }
        Some(Self {
            parent: fields.get(1)?.parse().ok()?,
            group: fields.get(2)?.parse().ok()?,
            session: fields.get(3)?.parse().ok()?,
            terminal: fields.get(4)?.parse().ok()?,
            started: fields.get(19)?.parse().ok()?,
        })
    }
}

/// The name of a process, as `ps -o comm` has it.
pub fn name_of(pid: u32) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = comm.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The children of process `pid`. None on a kernel that does not list them.
pub fn children_of(pid: u32) -> Vec<u32> {
    let threads = std::fs::read_dir(format!("/proc/{pid}/task"));
    threads
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .flat_map(|pids| {
            let parse = |pid: &str| pid.parse().ok();
            pids.split_ascii_whitespace()
                .filter_map(parse)
                .collect::<Vec<u32>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_line_of_a_process_whatever_its_name_is() {
        let line = |name: &str, state: &str| {
            format!(
                "42 ({name}) {state} 7 42 40 34817 42 4194304 1 0 0 0 0 0 0 0 20 0 1 0 98765 1 2"
            )
        };
        let expected = ProcessStat {
            parent: 7,
            group: 42,
            session: 40,
            terminal: 34817,
            started: 98765,
        };
        assert_eq!(ProcessStat::parse(&line("claude", "S")), Some(expected));
        assert_eq!(ProcessStat::parse(&line("a) Z 1 (b", "R")), Some(expected));
        assert_eq!(ProcessStat::parse(&line("claude", "Z")), None);
        assert_eq!(ProcessStat::parse("42 (claude) S"), None);

        let own = ProcessStat::of(std::process::id()).expect("this process");
        assert_eq!(ProcessStat::of(std::process::id()), Some(own));
        assert_eq!(own.parent, std::os::unix::process::parent_id());
    }
}
