use anyhow::Result;

fn main() -> Result<()> {
    for size in [1000, 10000, 50000] {
        let sample = ferrodb::benchmark::run(size)?;
        println!("{}", serde_json::to_string(&sample)?);
    }
    Ok(())
}
