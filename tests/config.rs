use sv_proxy::config::Config;

#[test]
fn parse_example_config() {
    let toml_str = r#"
        [proxy]
        bind = "0.0.0.0:27015"
        max_players = 128

        [[server]]
        name = "lobby"
        address = "127.0.0.1:27016"
        default = true
        max_players = 32

        [[server]]
        name = "darkrp-1"
        address = "127.0.0.1:27017"
        max_players = 64
    "#;

    let config: Config = toml::from_str(toml_str).unwrap();
    assert_eq!(config.servers.len(), 2);
    assert_eq!(config.default_server().name, "lobby");
    assert!(config.validate().is_ok());
}

#[test]
fn reject_no_default() {
    let toml_str = r#"
        [proxy]
        bind = "0.0.0.0:27015"
        max_players = 128

        [[server]]
        name = "lobby"
        address = "127.0.0.1:27016"
        max_players = 32
    "#;

    let config: Config = toml::from_str(toml_str).unwrap();
    assert!(config.validate().is_err());
}

#[test]
fn hot_reload_swaps_config() {
    let dir = std::env::temp_dir().join("sv_proxy_test_hot_reload");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("config.toml");

    let v1 = r#"
        [proxy]
        bind = "0.0.0.0:27015"
        max_players = 64

        [[server]]
        name = "lobby"
        address = "127.0.0.1:27016"
        default = true
        max_players = 32
    "#;
    std::fs::write(&path, v1).unwrap();

    let config = Config::load(&path).unwrap();
    let store = arc_swap::ArcSwap::new(std::sync::Arc::new(config));
    assert_eq!(store.load().proxy.max_players, 64);

    let v2 = v1.replace("max_players = 64", "max_players = 128");
    std::fs::write(&path, v2).unwrap();

    Config::hot_reload(&path, &store).unwrap();
    assert_eq!(store.load().proxy.max_players, 128);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hot_reload_keeps_old_on_error() {
    let dir = std::env::temp_dir().join("sv_proxy_test_hot_reload_err");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("config.toml");

    let valid = r#"
        [proxy]
        bind = "0.0.0.0:27015"
        max_players = 64

        [[server]]
        name = "lobby"
        address = "127.0.0.1:27016"
        default = true
        max_players = 32
    "#;
    std::fs::write(&path, valid).unwrap();

    let config = Config::load(&path).unwrap();
    let store = arc_swap::ArcSwap::new(std::sync::Arc::new(config));

    std::fs::write(&path, "garbage {{{{ not toml").unwrap();
    assert!(Config::hot_reload(&path, &store).is_err());
    assert_eq!(
        store.load().proxy.max_players,
        64,
        "Old config must survive bad reload"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
