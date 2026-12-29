mod areas;

fn main() -> anyhow::Result<()> {
    server::serve(areas::areas())
}
