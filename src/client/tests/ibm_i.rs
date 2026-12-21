use super::{build_connection_string, params, DatabaseSelection, PluginSettings};
use crate::client::{has_system_property, is_ibm_i_access};

fn settings() -> PluginSettings {
    PluginSettings {
        driver_name: Some("IBM i Access ODBC Driver".into()),
        ..Default::default()
    }
}

#[test]
fn recognizes_legacy_access_names_without_matching_other_db2_drivers() {
    assert!(is_ibm_i_access("iSeries Access ODBC Driver"));
    assert!(is_ibm_i_access("Client Access ODBC Driver (32-bit)"));
    assert!(!is_ibm_i_access("IBM DB2 ODBC DRIVER"));
    assert!(!is_ibm_i_access("IBM i Access ODBC Driver Backup"));
}

#[test]
fn detects_only_top_level_system_keys() {
    assert!(has_system_property("SYSTEM=host"));
    assert!(has_system_property("DBQ={A;B}; system =host"));
    assert!(!has_system_property("DBQ={A}};System=inside};Naming=1"));
    assert!(!has_system_property("OtherSystem=host;DBQ=System=host"));
}

#[test]
fn each_profile_supplies_its_own_system_even_with_a_default_port() {
    let settings = settings();
    let mut profile = params("secret");
    profile.database = DatabaseSelection::Single(String::new());
    for (host, port) in [("dev.example", None), ("qa.example", Some(50000))] {
        profile.host = Some(host.into());
        profile.port = port;
        assert_eq!(
            build_connection_string(&profile, &settings),
            format!("Driver={{IBM i Access ODBC Driver}};System={host};Uid=db2inst1;Pwd=secret")
        );
    }
}

#[test]
fn preserves_an_explicit_system_in_extra_properties() {
    let mut settings = settings();
    settings.extra_properties = Some("DBQ=APP; sYsTeM =old.example;".into());
    assert_eq!(
        build_connection_string(&params("secret"), &settings),
        "Driver={IBM i Access ODBC Driver};Database=sample;Uid=db2inst1;Pwd=secret;DBQ=APP; sYsTeM =old.example"
    );
}

#[test]
fn quotes_the_system_and_uses_access_ssl_with_a_named_database() {
    let mut settings = settings();
    settings.driver_name = Some("IBM I ACCESS ODBC DRIVER 64-bit".into());
    settings.extra_properties = Some("DBQ={A}};System=inside};Naming=1".into());
    settings.security = Some("ssl".into());
    let mut profile = params("p;w}d");
    profile.host = Some("host;other=1".into());
    assert_eq!(
        build_connection_string(&profile, &settings),
        "Driver={IBM I ACCESS ODBC DRIVER 64-bit};System={host;other=1};Database=sample;\
         Uid=db2inst1;Pwd={p;w}}d};SSL=1;DBQ={A}};System=inside};Naming=1"
    );
}
