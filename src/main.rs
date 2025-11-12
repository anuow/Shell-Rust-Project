use std::io::{self, Write};
use std::process;
use std::fs;
use std::process::Stdio;
use std::os::unix::process::CommandExt;
use std::rc::Rc;
use std::cell::RefCell;
use nix::libc;
use nix::unistd::{pipe, close};
use libc::{dup, dup2};
use rustyline::{Editor, Config, CompletionType, error::ReadlineError};
use rustyline::completion::{Completer, Pair};
use rustyline::hint::Hinter;
use rustyline::highlight::Highlighter;
use rustyline::validate::Validator;
use rustyline::Helper;

// Safe wrapper for libc::dup2 returning io::Result
fn safe_dup2(oldfd: libc::c_int, newfd: libc::c_int) -> io::Result<()> {
    let res = unsafe { libc::dup2(oldfd, newfd) };
    if res == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

enum Command {
    Exit(Option<i32>),
    Echo(String, Option<(String, bool)>, Option<(String, bool)>),
    Type(String),
    Pwd,
    History(Option<(String, Option<String>)>),
    Cd(String),
    Pipeline(Box<Command>, Box<Command>),
    External(Vec<String>, Option<(String, bool)>, Option<(String, bool)>),
    NotFound(String),
}


impl Command {
    fn from_input(input: &str) -> Self {
        let trimmed = input.trim();
        let mut parts = Vec::new();
        let mut current = String::new();
        let mut in_single_quote = false;
        let mut in_double_quote = false;


        if let Some(pos) = input.find('|') {
            let (left, right) = input.split_at(pos);
            let right = &right[1..];
            return Command::Pipeline(
                Box::new(Command::from_input(left.trim())),
                Box::new(Command::from_input(right.trim())),
            );
        }


        let mut chars = trimmed.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if in_single_quote => current.push('\\'),
                '\\' if in_double_quote => {
                    if let Some(&next) = chars.peek() {
                        if next == '"' || next == '\\' || next == '$' || next == '`' {
                            chars.next();
                            current.push(next);
                        } else {
                            chars.next();
                            current.push('\\');
                            current.push(next);
                        }
                    } else {
                        current.push('\\');
                    }
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                }
                '\'' if !in_double_quote => in_single_quote = !in_single_quote,
                '"' if !in_single_quote => in_double_quote = !in_double_quote,
                ' ' | '\t' if !in_single_quote && !in_double_quote => {
                    if !current.is_empty() {
                        parts.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(c),
            }
        }


        if !current.is_empty() {
            parts.push(current);
        }


        let mut stdout_redirect: Option<(String, bool)> = None;
        let mut stderr_redirect: Option<(String, bool)> = None;
        let mut filtered = Vec::new();
        let mut iter = parts.into_iter();


        while let Some(p) = iter.next() {
            match p.as_str() {
                ">" | "1>" => {
                    if let Some(file) = iter.next() {
                        stdout_redirect = Some((file, false));
                    }
                }
                ">>" | "1>>" => {
                    if let Some(file) = iter.next() {
                        stdout_redirect = Some((file, true));
                    }
                }
                "2>" => {
                    if let Some(file) = iter.next() {
                        stderr_redirect = Some((file, false));
                    }
                }
                "2>>" => {
                    if let Some(file) = iter.next() {
                        stderr_redirect = Some((file, true));
                    }
                }
                _ => filtered.push(p),
            }
        }


        if filtered.is_empty() {
            return Command::NotFound(String::new());
        }


        match filtered[0].as_str() {
            "exit" => {
                let code = filtered.get(1).and_then(|c| c.parse::<i32>().ok());
                Command::Exit(code)
            }
            "echo" => {
                let output = filtered[1..].join(" ");
                Command::Echo(output, stdout_redirect, stderr_redirect)
            }
            "type" => {
                if let Some(arg) = filtered.get(1) {
                    Command::Type(arg.clone())
                } else {
                    Command::NotFound("type".into())
                }
            }
            "pwd" => Command::Pwd,
            "cd" => {
                if let Some(path) = filtered.get(1) {
                    Command::Cd(path.clone())
                } else {
                    Command::Cd(String::new())
                }
            }
            "history" => {
                if let Some(arg1) = filtered.get(1) {
                    if arg1 == "-r" || arg1 == "-w" || arg1 == "-a" {
                        let path = filtered.get(2).cloned();
                        return Command::History(Some((arg1.clone(), path)));
                    }
                }
                Command::History(None)
            }


            _ => Command::External(filtered, stdout_redirect, stderr_redirect),
        }
    }
}


struct CompletionState {
    last_prefix: String,
    tab_press_count: usize,
    last_matches: Vec<String>,
}


struct RLHelper {
    state: Rc<RefCell<CompletionState>>,
}


fn longest_common_prefix(strings: &[String]) -> String {
    if strings.is_empty() {
        return String::new();
    }
    let mut prefix = strings[0].clone();
    'outer: for s in strings.iter() {
        let len = prefix.len().min(s.len());
        for i in 0..len {
            if prefix.as_bytes()[i] != s.as_bytes()[i] {
                prefix.truncate(i);
                continue 'outer;
            }
        }
        prefix.truncate(len);
    }
    prefix
}


impl Helper for RLHelper {}
impl Completer for RLHelper {
    type Candidate = Pair;


    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &rustyline::Context<'_>,
    ) -> Result<(usize, Vec<Pair>), ReadlineError> {
        let start = line[..pos].rfind(|c: char| c.is_whitespace()).map(|i| i + 1).unwrap_or(0);
        if start != 0 {
            return Ok((start, vec![]));
        }


        let token = &line[start..pos];
        let mut matches: Vec<String> = Vec::new();


        let builtins = ["echo", "exit"];
        for b in builtins.iter() {
            if b.starts_with(token) {
                matches.push(b.to_string());
            }
        }


        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        if let Ok(file_type) = entry.file_type() {
                            if file_type.is_file() {
                                if let Ok(file_name_os) = entry.file_name().into_string() {
                                    if file_name_os.starts_with(token) {
                                        #[cfg(unix)]
                                        {
                                            use std::os::unix::fs::PermissionsExt;
                                            if let Ok(metadata) = entry.metadata() {
                                                if metadata.permissions().mode() & 0o111 != 0 {
                                                    matches.push(file_name_os.clone());
                                                }
                                            }
                                        }
                                        #[cfg(not(unix))]
                                        {
                                            matches.push(file_name_os.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }


        matches.sort();
        matches.dedup();


        let mut state = self.state.borrow_mut();


        if token == state.last_prefix {
            state.tab_press_count += 1;
        } else {
            state.last_prefix = token.to_string();
            state.tab_press_count = 1;
            state.last_matches = matches.clone();
        }


        let lcp = longest_common_prefix(&matches);


        if lcp.len() > token.len() {
            let replacement = if matches.len() == 1 {
                format!("{} ", lcp)
            } else {
                lcp.clone()
            };
            return Ok((start, vec![Pair {
                display: lcp,
                replacement,
            }]));
        }


        if matches.len() > 1 {
            if state.tab_press_count == 1 {
                print!("\x07");
                io::stdout().flush().unwrap();
                return Ok((start, vec![]));
            } else if state.tab_press_count == 2 {
                println!();
                println!("{}", matches.join("  "));
                print!("$ {}", token);
                io::stdout().flush().unwrap();
                return Ok((start, vec![]));
            }
        } else if matches.len() == 1 {
            return Ok((start, vec![Pair {
                display: matches[0].clone(),
                replacement: format!("{} ", matches[0]),
            }]));
        }


        Ok((start, vec![]))
    }
}


impl Hinter for RLHelper {
    type Hint = String;
    fn hint(&self, _line: &str, _pos: usize, _ctx: &rustyline::Context<'_>) -> Option<String> {
        None
    }
}
impl Highlighter for RLHelper {}
impl Validator for RLHelper {}


fn run_builtin_redirect<F>(target_fd: i32, pipe_fd: i32, action: F)
where
    F: FnOnce(),
{
    let saved_fd = unsafe { dup(target_fd) };
    unsafe { dup2(pipe_fd, target_fd) };
    action();
    unsafe { dup2(saved_fd, target_fd) };
    close(saved_fd);
}


// Parse pipeline input into multiple Command structs
fn parse_pipeline(input: &str) -> Vec<Command> {
    input.split('|').map(|s| Command::from_input(s.trim())).collect()
}

fn execute_pipeline(commands: &[Command]) {
    let n = commands.len();
    if n == 0 {
        return;
    }

    // Create pipes
    let mut pipes = Vec::new();
    for _ in 0..n - 1 {
        pipes.push(pipe().expect("pipe() failed"));
    }

    for i in 0..n {
        let fork_result = unsafe { nix::unistd::fork() };
        match fork_result {
            Ok(nix::unistd::ForkResult::Child) => {
                // In child process

                // If not the first command, replace stdin with read end of previous pipe
                if i > 0 {
                    let (read_fd, _) = pipes[i - 1];
                    safe_dup2(read_fd, libc::STDIN_FILENO).expect("dup2 stdin failed");
                }

                // If not the last command, replace stdout with write end of current pipe
                if i < n - 1 {
                    let (_, write_fd) = pipes[i];
                    safe_dup2(write_fd, libc::STDOUT_FILENO).expect("dup2 stdout failed");
                }

                // Close all pipe fds in child
                for &(rfd, wfd) in &pipes {
                    close(rfd).ok();
                    close(wfd).ok();
                }

                // Execute the command
                let cmd = &commands[i];
                match cmd {
                    Command::Echo(text, _, _) => {
                        println!("{}", text);
                        io::stdout().flush().unwrap();
                        process::exit(0);
                    }
                    Command::Type(name) => {
                        let builtins = ["echo", "exit", "type", "pwd", "cd", "history"];
                        if builtins.contains(&name.as_str()) {
                            println!("{name} is a shell builtin");
                        } else {
                            println!("{name}: not found");
                        }
                        io::stdout().flush().unwrap();
                        process::exit(0);
                    }
                    Command::External(prog, _, _) => {
                        let err = process::Command::new(&prog[0])
                            .args(&prog[1..])
                            .exec(); // replaces the child process
                        eprintln!("Failed to exec {}: {}", prog[0], err);
                        process::exit(1);
                    }
                    _ => {
                        eprintln!("Unsupported command in pipeline");
                        process::exit(1);
                    }
                }
            }
            Ok(nix::unistd::ForkResult::Parent { .. }) => {
                // Parent continues looping to fork next commands
            }
            Err(e) => {
                eprintln!("fork failed: {}", e);
                break;
            }
        }
    }

    // Parent closes all pipe fds
    for &(rfd, wfd) in &pipes {
        close(rfd).ok();
        close(wfd).ok();
    }

    // Parent waits for all child processes
    for _ in 0..n {
        let _ = nix::sys::wait::wait();
    }
}


fn main() {
    let mut last_appended_index = 0;
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .build();

    let completion_state = Rc::new(RefCell::new(CompletionState {
        last_prefix: String::new(),
        tab_press_count: 0,
        last_matches: Vec::new(),
    }));

    let mut rl = Editor::with_config(config);
    rl.set_helper(Some(RLHelper {
        state: Rc::clone(&completion_state),
    }));

    let mut command_history: Vec<String> = Vec::new();


    let histfile = std::env::var("HISTFILE").ok();
    if let Some(ref path) = histfile {
        if let Ok(contents) = std::fs::read_to_string(path) {
            for line in contents.lines().filter(|l| !l.trim().is_empty()) {
                command_history.push(line.to_string());
                rl.add_history_entry(line);
            }
        }
    }


    loop {
        let prompt = "$ ";
        let readline = rl.readline(prompt);

        match readline {
            Ok(line) => {
                let line = line.trim_end().to_string();
                if !line.is_empty() {
                    command_history.push(line.clone());
                    rl.add_history_entry(line.as_str());
                }
                completion_state.borrow_mut().tab_press_count = 0;

                if line.contains('|') {
                    let commands = parse_pipeline(&line);
                    execute_pipeline(&commands);
                } else {
                    match Command::from_input(&line) {
                        Command::Exit(code) => {
                            if let Some(ref path) = histfile {
                                if let Ok(mut file) = std::fs::File::create(path) {
                                    for cmd in &command_history {
                                        writeln!(file, "{}", cmd).unwrap();
                                    }
                                }
                            }

                            process::exit(code.unwrap_or(0))
                        },
                        Command::Echo(output, stdout_redirect, stderr_redirect) => {
                            if let Some((filename, append)) = stdout_redirect {
                                let mut file_opts = fs::OpenOptions::new();
                                file_opts.write(true).create(true);
                                if append {
                                    file_opts.append(true);
                                } else {
                                    file_opts.truncate(true);
                                }
                                let mut file = file_opts.open(&filename)
                                    .expect("failed to open stdout redirect file");
                                writeln!(file, "{}", output).unwrap();
                            } else {
                                println!("{}", output);
                            }
                            if let Some((filename, append)) = stderr_redirect {
                                let mut file_opts = fs::OpenOptions::new();
                                file_opts.write(true).create(true);
                                if append {
                                    file_opts.append(true);
                                } else {
                                    file_opts.truncate(true);
                                }
                                let _ = file_opts.open(&filename).expect("failed to open stderr redirect file");
                            }
                            io::stdout().flush().unwrap();
                        }
                        Command::Pwd => {
                            if let Ok(path) = std::env::current_dir() {
                                println!("{}", path.display());
                            } else {
                                eprintln!("pwd: failed to get current directory");
                            }
                        }
                        Command::Cd(path) => {
                            let target = if path.is_empty() {
                                continue;
                            } else if path == "~" {
                                std::env::var("HOME").unwrap_or_else(|_| String::from("/"))
                            } else {
                                path
                            };
                            if let Err(_) = std::env::set_current_dir(&target) {
                                eprintln!("cd: {}: No such file or directory", target);
                            }
                        }
                        Command::Type(name) => {
                            let builtins = ["echo", "exit", "type", "pwd", "cd", "history"];
                            if builtins.contains(&name.as_str()) {
                                println!("{name} is a shell builtin");
                                continue;
                            }
                            if let Ok(path_var) = std::env::var("PATH") {
                                let mut found = false;
                                for dir in std::env::split_paths(&path_var) {
                                    let full_path = dir.join(&name);
                                    if full_path.exists() {
                                        #[cfg(unix)]
                                        {
                                            use std::os::unix::fs::PermissionsExt;
                                            if let Ok(meta) = std::fs::metadata(&full_path) {
                                                if meta.permissions().mode() & 0o111 != 0 {
                                                    println!("{name} is {}", full_path.display());
                                                    found = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                if !found {
                                    println!("{name}: not found");
                                }
                            } else {
                                println!("{name}: not found");
                            }
                        }
                        Command::External(filtered, stdout_redirect, stderr_redirect) => {
                            let cmd_name = &filtered[0];
                            let args = &filtered[1..];

                            if let Ok(path_var) = std::env::var("PATH") {
                                let mut found = false;
                                for dir in std::env::split_paths(&path_var) {
                                    let full_path = dir.join(cmd_name);
                                    if full_path.exists() {
                                        found = true;
                                        let mut cmd = process::Command::new(&full_path);
                                        cmd.arg0(cmd_name);
                                        cmd.args(args);

                                        if let Some((filename, append)) = stdout_redirect {
                                            let mut file_opts = fs::OpenOptions::new();
                                            file_opts.write(true).create(true);
                                            if append {
                                                file_opts.append(true);
                                            } else {
                                                file_opts.truncate(true);
                                            }
                                            let file = file_opts.open(&filename).expect("failed to open stdout redirect file");
                                            cmd.stdout(Stdio::from(file));
                                        }

                                        if let Some((filename, append)) = stderr_redirect {
                                            let mut file_opts = fs::OpenOptions::new();
                                            file_opts.write(true).create(true);
                                            if append {
                                                file_opts.append(true);
                                            } else {
                                                file_opts.truncate(true);
                                            }
                                            let file = file_opts.open(&filename).expect("failed to open stderr redirect file");
                                            cmd.stderr(Stdio::from(file));
                                        }

                                        let status = cmd.status();
                                        if let Ok(status) = status {
                                            if !status.success() {}
                                        } else {
                                            eprintln!("{cmd_name}: failed to execute");
                                        }
                                        break;
                                    }
                                }
                                if !found {
                                    println!("{cmd_name}: command not found");
                                }
                            }
                        }
                        Command::NotFound(cmd) => {
                            eprintln!("{}: command not found", cmd);
                        }
                        Command::Pipeline(_, _) => {
                            // This case no longer occurs here because pipelines are handled before
                        }
                        Command::History(Some((subcmd, maybe_path))) => {
                            if subcmd == "-r" {
                                if let Some(path) = maybe_path {
                                    match std::fs::read_to_string(&path) {
                                        Ok(contents) => {
                                            for line in contents.lines().filter(|line| !line.trim().is_empty()) {
                                                command_history.push(line.to_string());
                                                rl.add_history_entry(line);
                                            }
                                        }
                                        Err(e) => eprintln!("history: failed to read {}: {}", path, e),
                                    }
                                } else {
                                    eprintln!("history: missing file path for -r option");
                                }
                            } else if subcmd == "-w" {
                                if let Some(path) = maybe_path {
                                    match std::fs::File::create(&path) {
                                        Ok(mut file) => {
                                            for cmd in &command_history {
                                                writeln!(file, "{}", cmd).unwrap();
                                            }
                                        }
                                        Err(e) => eprintln!("history: failed to write {}: {}", path, e),
                                    }
                                } else {
                                    eprintln!("history: missing file path for -w option");
                                }
                                continue; // silence output
                            } else if subcmd == "-a" {
                                if let Some(path) = maybe_path {
                                    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                                        Ok(mut file) => {
                                            for cmd in command_history.iter().skip(last_appended_index) {
                                                writeln!(file, "{}", cmd).unwrap();
                                            }
                                            
                                            last_appended_index = command_history.len();
                                        }
                                        Err(e) => eprintln!("history: failed to append {}: {}", path, e),
                                    }
                                } else {
                                    eprintln!("history: missing file path for -a option");
                                }
                                continue; // silence output
                            } else {
                                eprintln!("history: unsupported option {}", subcmd);
                            }
                        }



                        Command::History(None) => {
                            // detect optional numeric argument
                            let mut parts = line.split_whitespace();
                            let _ = parts.next(); // skip "history"
                            if let Some(arg) = parts.next() {
                                if let Ok(n) = arg.parse::<usize>() {
                                    let total = command_history.len();
                                    let start = total.saturating_sub(n);
                                    for (index, cmd) in command_history.iter().enumerate().skip(start) {
                                        println!("    {}  {}", index + 1, cmd);
                                    }
                                    continue;
                                }
                            }
                            // default: print full history
                            for (index, cmd) in command_history.iter().enumerate() {
                                println!("    {}  {}", index + 1, cmd);
                            }
                        }




                    }
                }
            }
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => break,
            Err(err) => {
                eprintln!("Error reading line: {:?}", err);
                break;
            }
        }
        
    }
}
