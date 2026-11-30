fn main() -> anyhow::Result<()> {
    std::fs::create_dir_all("protocol/certs")?;
    std::fs::create_dir_all("server/certs")?;

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])?;

    std::fs::write("protocol/certs/cert.der", cert.cert.der())?;
    std::fs::write("server/certs/key.der", cert.key_pair.serialize_der())?;

    println!("✅ Certificados generados correctamente:");
    println!("   -> protocol/certs/cert.der");
    println!("   -> server/certs/key.der");
    Ok(())
}
