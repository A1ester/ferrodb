//! Line-oriented shell for the embedded engine.
use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::Result;
use serde_json::Value;

use crate::sql::{Database, QueryResult};

const HELP: &str = "\
Finish SQL with a semicolon. Strings escape apostrophes with ''.
.tables          List tables and row counts
.schema TABLE    Describe a table
.checkpoint      Flush pending pages
.help            Show this help
.quit, .exit     Close the shell";

pub fn run(db: &mut Database) -> Result<()> {
    let stdin = io::stdin();
    run_with_io(db, stdin.lock(), io::stdout().lock(), stdin.is_terminal())
}

/// Run the same shell over streams, optionally displaying terminal prompts.
pub fn run_with_io(
    db: &mut Database,
    mut input: impl BufRead,
    mut output: impl Write,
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
                submit(db, &mut output, &script.text)?;
            }
            break;
        }
        if script.text.is_empty() && line.trim_start().starts_with('.') {
            let args: Vec<_> = line.split_whitespace().collect();
            match args.as_slice() {
                [".quit"] | [".exit"] => break,
                [".help"] => writeln!(output, "{HELP}")?,
                [".tables"] => submit(db, &mut output, "SHOW TABLES")?,
                [".schema", name]
                    if name
                        .trim_end_matches(';')
                        .chars()
                        .all(|c| c == '_' || c.is_alphanumeric()) =>
                {
                    submit(db, &mut output, &format!("DESCRIBE {name}"))?
                }
                [".checkpoint"] => {
                    db.checkpoint()?;
                    writeln!(output, "Checkpoint complete")?;
                }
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
                submit(db, &mut output, &script.text)?;
            }
            script = Script::default();
        }
    }
    Ok(())
}

fn submit(db: &mut Database, output: &mut impl Write, sql: &str) -> Result<()> {
    let result = db.execute_batch(sql);
    //A runtime error can follow successful writes in the same batch.
    db.checkpoint()?;
    match result {
        Ok(results) => {
            for query in results {
                print_result(output, query)?;
            }
        }
        Err(error) => writeln!(output, "Error: {error}")?,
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
