fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("render") {
        let result = veoveo_mcp_usd::render::run(&args[1..]);
        if matches!(&result, Err(error) if error.is::<veoveo_mcp_usd::render::NoVisibleGeometry>())
        {
            std::process::exit(i32::from(veoveo_mcp_usd::render::NO_VISIBLE_GEOMETRY_EXIT));
        }
        return result;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(veoveo_mcp_usd::server::run())
}
