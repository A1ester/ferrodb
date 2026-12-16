//! Line-oriented shell for the embedded engine.
use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::{bail, Result};
use serde_json::Value;

use crate::sql::{Database, Operator, QueryResult};

const HELP: &str = "\
Finish SQL with a semicolon. Strings escape apostrophes with ''.
.tables          List tables and row counts
.schema TABLE    Describe a table
.checkpoint      Flush pending pages
.vacuum          Compact tables and indexes
.help            Show this help
.quit, .exit     Close the shell";

pub fn run(db: &mut Database) -> Result<()> {
    let stdin = io::stdin();
    run_with_io(db, stdin.lock(), io::stdout().lock(), stdin.is_terminal())
}

/// Run the same shell over streams, optionally displaying terminal prompts.
pub fn run_with_io(
    db: &mut Database,
    input: impl BufRead,
    mut output: impl Write,
    interactive: bool,
) -> Result<()> {
    let result = read_commands(db, input, &mut output, interactive);
    //EOF, .quit, a broken pipe and input errors must never commit an open batch.
    if db.in_transaction() && !db.pool.is_faulted() {
        db.execute("ROLLBACK")?;
        if result.is_ok() {
            if !interactive {
                bail!("uncommitted transaction rolled back at end of script");
            }
            writeln!(output, "Open transaction rolled back.")?;
        }
    }
    result
}

fn read_commands(
    db: &mut Database,
    mut input: impl BufRead,
    output: &mut impl Write,
    interactive: bool,
) -> Result<()> {
    if interactive {
        writeln!(output, "FerroDB  |  .help for commands")?;
    }
    let mut script = Script::default();
    let mut line = String::new();
    loop {
        if interactive {
            let prompt = if script.text.is_empty() {
                "ferrodb> "
            } else {
                "     ... "
            };
            write!(output, "{prompt}")?;
            output.flush()?;
        }
        line.clear();
        if input.read_line(&mut line)? == 0 {
            if !script.text.is_empty() {
                submit(db, output, &script.text, interactive)?;
            }
            break;
        }
        if script.text.is_empty() && line.trim_start().starts_with('.') {
            let args: Vec<_> = line.split_whitespace().collect();
            match args.as_slice() {
                [".quit"] | [".exit"] => break,
                [".help"] => writeln!(output, "{HELP}")?,
                [".tables"] => submit(db, output, "SHOW TABLES", interactive)?,
                [".schema", name]
                    if name
                        .trim_end_matches(';')
                        .chars()
                        .all(|c| c == '_' || c.is_alphanumeric()) =>
                {
                    submit(db, output, &format!("DESCRIBE {name}"), interactive)?
                }
                [".vacuum"] => submit(db, output, "VACUUM", interactive)?,
                [".checkpoint"] => match db.checkpoint() {
                    Ok(()) => writeln!(output, "Checkpoint complete")?,
                    Err(e) if interactive => writeln!(output, "Error: {e}")?,
                    Err(e) => return Err(e),
                },
                _ if !interactive => bail!("Unknown command or arguments: {}", line.trim()),
                _ => writeln!(
                    output,
                    "Unknown command or arguments. Type .help for usage."
                )?,
            }
            continue;
        }
        script.push(&line);
        if script.finished() {
            if script.has_sql {
                submit(db, output, &script.text, interactive)?;
            }
            script = Script::default();
        }
    }
    Ok(())
}

fn submit(db: &mut Database, output: &mut impl Write, sql: &str, interactive: bool) -> Result<()> {
    match db.execute_batch(sql) {
        Ok(results) => {
            for query in results {
                print_result(output, query)?;
            }
        }
        Err(error) if interactive && !db.pool.is_faulted() => writeln!(output, "Error: {error}")?,
        Err(error) => return Err(error),
    }
    Ok(())
}

fn print_result(output: &mut impl Write, result: QueryResult) -> Result<()> {
    if !result.columns.is_empty() {
        writeln!(output, "{}", result.columns.join(" | "))?;
        for row in &result.rows {
            for (index, value) in row.iter().enumerate() {
                if index > 0 {
                    write!(output, " | ")?;
                }
                match value {
                    Value::String(text) => write!(output, "{text}")?,
                    other => write!(output, "{other}")?,
                }
            }
            writeln!(output)?;
        }
    }
    if matches!(result.kind.as_str(), "explain" | "analyze") {
        if let Some(plan) = &result.operator {
            print_plan(output, plan, 0)?;
        }
    }
    writeln!(
        output,
        "{}  rows={}  affected={}  scanned={}  reads={}  {:.3} ms",
        result.plan,
        result.rows.len(),
        result.affected,
        result.scanned_rows,
        result.page_reads,
        result.elapsed_ms,
    )?;
    Ok(())
}

fn print_plan(output: &mut impl Write, op: &Operator, depth: usize) -> io::Result<()> {
    write!(
        output,
        "{}{}  estimated={}",
        "  ".repeat(depth),
        op.name,
        op.estimated_rows
    )?;
    if let (Some(rows), Some(pages), Some(us)) = (op.actual_rows, op.pages, op.elapsed_us) {
        write!(output, "  actual={rows}  pages={pages}  {us:.3} us")?;
    }
    if let Some(note) = &op.details {
        write!(output, "  {note}")?;
    }
    writeln!(output)?;
    for child in &op.children {
        print_plan(output, child, depth + 1)?;
    }
    Ok(())
}

#[derive(Default, PartialEq)]
enum Mode {
    #[default]
    Normal,
    String,
    Comment,
}

//Only decide when to submit. SQL tokenization and errors belong to the parser.
#[derive(Default)]
struct Script {
    text: String,
    mode: Mode,
    has_sql: bool,
    terminated: bool,
}

impl Script {
    fn push(&mut self, line: &str) {
        self.text.push_str(line);
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            match self.mode {
                Mode::String => {
                    if ch == '\'' && chars.next_if_eq(&'\'').is_none() {
                        self.mode = Mode::Normal;
                    }
                }
                Mode::Comment => {
                    if ch == '*' && chars.next_if_eq(&'/').is_some() {
                        self.mode = Mode::Normal;
                    }
                }
                Mode::Normal => match ch {
                    '-' if chars.next_if_eq(&'-').is_some() => break,
                    '/' if chars.next_if_eq(&'*').is_some() => self.mode = Mode::Comment,
                    ';' => self.terminated = true,
                    c if c.is_whitespace() => {}
                    _ => {
                        self.has_sql = true;
                        self.terminated = false;
                        if ch == '\'' {
                            self.mode = Mode::String;
                        }
                    }
                },
            }
        }
    }

    fn finished(&self) -> bool {
        self.mode == Mode::Normal && (!self.has_sql || self.terminated)
    }
}
