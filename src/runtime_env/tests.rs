use super::*;
use serde_json::json;

fn env(value: serde_json::Value) -> ApplicationEnv {
    serde_json::from_value(value).unwrap()
}

fn resolve(
    env: &ApplicationEnv,
    layers: &[SkillEnvLayer],
) -> Result<Vec<(String, String)>, EnvError> {
    resolve_environment(Some(1), env, layers, &FrozenSkillSnapshot::empty(), vec![])
}

#[test]
fn static_dotenv_literals_and_rejections() {
    let parsed = parse_dotenv(" # comment\r\n\r\n API_KEY = ' a ${HOME} $(touch nope) `id` \\n ' \r\nEMPTY=\nMixed_Case=\"literal # not comment\"\nHASH=x#y\nexport \tFOO=bar\nexport=plain\n").unwrap();
    assert_eq!(parsed.0["API_KEY"], " a ${HOME} $(touch nope) `id` \\n ");
    assert_eq!(parsed.0["EMPTY"], "");
    assert_eq!(parsed.0["Mixed_Case"], "literal # not comment");
    assert_eq!(parsed.0["HASH"], "x#y");
    assert_eq!(parsed.0["FOO"], "bar");
    assert_eq!(parsed.0["export"], "plain");
    assert!(!format!("{parsed:?}").contains("touch nope"));

    for (text, expected) in [
        ("API_KEY='secret", "line 1: unbalanced quotes"),
        ("API_KEY=secret\"", "line 1: unbalanced quotes"),
        (
            "API_KEY=one\nAPI_KEY=secret",
            "line 2: runtime_env_duplicate: API_KEY",
        ),
        ("\n# x\nNO_EQUALS secret", "line 3: expected NAME=VALUE"),
        ("API_KEY=secret\0", "line 1: runtime_env_value: API_KEY"),
        ("API_KEY='multi\nline'", "line 1: unbalanced quotes"),
        (
            "API_KEY=one\rtwo",
            "line 1: carriage return inside the line",
        ),
        (
            "A=b\r\nLD_PRELOAD=secret",
            "line 2: runtime_env_reserved: LD_PRELOAD",
        ),
        ("secret-token=x", "line 1: runtime_env_name"),
        ("export export A=secret", "line 1: runtime_env_name"),
    ] {
        assert_eq!(parse_dotenv(text).unwrap_err(), expected);
    }
}

#[test]
fn only_variables_that_act_before_the_command_are_reserved() {
    for name in [
        "API_KEY",
        "service_url",
        "_A",
        "a1",
        "NODE_ENV",
        "GIT_AUTHOR_NAME",
        "PYTHONUNBUFFERED",
        "PERL5LIB",
        "RUBYOPT",
        "JAVA_HOME",
        "SSL_CERT_FILE",
        "CURL_HOME",
        "https_proxy",
        "NO_PROXY",
    ] {
        validate_application_pair(name, "literal ${HOME}\nvalue").unwrap();
    }
    for name in ["", "1A", "A-B", "A=B", "BASH_FUNC_x%%", "\u{c5}", "A\0B"] {
        let error = validate_application_pair(name, "secret").unwrap_err();
        // The name can be something that was pasted by mistake, so it is not repeated.
        assert_eq!(error.to_string(), "runtime_env_name");
    }
    for name in [
        "PATH",
        "HOME",
        "SHELL",
        "ENV",
        "BASH_ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "IFS",
        "CDPATH",
        "PWD",
        "OLDPWD",
        "SHLVL",
        "PS4",
        "PROMPT_COMMAND",
        "GLOBIGNORE",
        "TMPDIR",
        "TMP",
        "TEMP",
        "GLIBC_TUNABLES",
        "GCONV_PATH",
        "LOCPATH",
        "NLSPATH",
        "AGENT_RUNTIME_TOKEN",
        "AGENT_FETCH_CONTROL_FD",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_X",
        "PROOT_X",
        "MALLOC_X",
    ] {
        for name in [name.to_string(), name.to_ascii_lowercase()] {
            let error = validate_application_pair(&name, "secret").unwrap_err();
            assert_eq!(error.to_string(), format!("runtime_env_reserved: {name}"));
        }
    }
    validate_application_pair(&"A".repeat(128), &"x".repeat(2048)).unwrap();
    assert!(validate_application_pair(&"A".repeat(129), "").is_err());
    assert!(validate_application_pair("A", &"x".repeat(2049)).is_err());
    assert!(validate_application_pair("A", "x\0y").is_err());
}

#[test]
fn ordered_layers_base_override_and_invalid_shadowed_values() {
    let layers: Vec<SkillEnvLayer> = serde_json::from_value(json!([
        {"source":"inline", "name":"first", "env":{"A":"first","B":"first"}},
        {"source":"bot-local", "name":"second", "env":{"A":"second","B":"second"}}
    ]))
    .unwrap();
    let result: BTreeMap<_, _> = resolve(&env(json!({"A":"base"})), &layers)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(result["A"], "base");
    assert_eq!(result["B"], "second");
    let bad = SkillEnvLayer::Inline {
        name: "bad".into(),
        env: env(json!({"PATH":"secret"})),
    };
    assert_eq!(
        resolve(&env(json!({"A":"ok"})), &[bad]).unwrap_err().code,
        ErrorCode::RuntimeEnvReserved
    );
    assert!(
        resolve(
            &ApplicationEnv::default(),
            &[layers[0].clone(), layers[0].clone()]
        )
        .is_err()
    );
    assert!(resolve(&ApplicationEnv::default(), &[]).unwrap().is_empty());
}

#[test]
fn versions_shapes_and_duplicate_json_keys_fail_closed() {
    for raw in [r#"{"A":"one","A":"two"}"#, r#"{"A":null}"#, r#"{"A":2}"#] {
        assert!(serde_json::from_str::<ApplicationEnv>(raw).is_err());
    }
    for raw in [
        r#"{"source":"bot-local","name":"s","env":{},"skill_sha256":"x"}"#,
        r#"{"source":"runtime-global","name":"s","skill_sha256":"x","env":{}}"#,
        r#"{"source":"other","name":"s","env":{}}"#,
        r#"{"source":"bot-local","source":"runtime-global","name":"s","env":{}}"#,
        r#"{"source":"bot-local","name":"s","name":"s","env":{}}"#,
        r#"{"source":"bot-local","name":"s","env":{},"extra":1}"#,
        r#"{"source":"inline","name":"s","env":{"A":"one","A":"two"}}"#,
        r#"{"source":"inline","env":{}}"#,
        r#"{"source":"runtime-global","name":"s"}"#,
    ] {
        assert!(serde_json::from_str::<SkillEnvLayer>(raw).is_err());
    }
    for raw in [
        r#"{"source":"inline","name":"s"}"#,
        r#"{"source":"inline","name":"s","env":null}"#,
    ] {
        serde_json::from_str::<SkillEnvLayer>(raw).unwrap();
    }
    let skills = FrozenSkillSnapshot::empty();
    for version in [None, Some(0), Some(2)] {
        assert_eq!(
            resolve_environment(version, &env(json!({"A":"x"})), &[], &skills, vec![])
                .unwrap_err()
                .code,
            ErrorCode::RuntimeEnvVersion
        );
    }
    resolve_environment(None, &ApplicationEnv::default(), &[], &skills, vec![]).unwrap();
    let missing = SkillEnvLayer::RuntimeGlobal {
        name: "unknown".into(),
        skill_sha256: "0".repeat(64),
    };
    assert_eq!(
        resolve(&ApplicationEnv::default(), &[missing])
            .unwrap_err()
            .code,
        ErrorCode::RuntimeEnvSkill
    );
    let path = SkillEnvLayer::Inline {
        name: "../outside".into(),
        env: ApplicationEnv::default(),
    };
    assert_eq!(
        resolve(&ApplicationEnv::default(), &[path])
            .unwrap_err()
            .code,
        ErrorCode::RuntimeEnvSkill
    );
}

#[test]
fn budgets_include_overridden_items_and_escaping_but_not_the_runtime_variables() {
    let mut map = BTreeMap::new();
    for i in 0..64 {
        map.insert(format!("A{i}"), String::new());
    }
    resolve(&ApplicationEnv(map.clone()), &[]).unwrap();
    map.insert("A64".into(), String::new());
    assert!(resolve(&ApplicationEnv(map), &[]).is_err());
    let layer = |name: &str| SkillEnvLayer::Inline {
        name: name.into(),
        env: env(json!({"A":"x".repeat(2048)})),
    };
    assert!(
        resolve(
            &ApplicationEnv::default(),
            &[layer("a"), layer("b"), layer("c"), layer("d")]
        )
        .is_err()
    );
    assert!(resolve(&env(json!({"A":"\u{1}".repeat(1400)})), &[]).is_err());

    let mut pairs: Vec<(String, String)> = (0..4)
        .map(|i| (format!("A{i}"), "x".repeat(2048)))
        .collect();
    let overhead = serde_json::to_vec(&pairs).unwrap().len() - 8192;
    pairs[3].1 = "x".repeat(8192 - overhead - 6144);
    assert!(pairs[3].1.len() <= 2048);
    assert_eq!(serde_json::to_vec(&pairs).unwrap().len(), 8192);
    validate_final_environment(&pairs).unwrap();
    pairs[3].1.push('x');
    assert_eq!(
        validate_final_environment(&pairs).unwrap_err().code,
        ErrorCode::RuntimeEnvLimit
    );
    pairs[3].1.pop();
    let runtime = [
        ("PATH", "/bin"),
        ("HOME", "/tmp"),
        ("AGENT_FETCH_CONTROL_FD", "4"),
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()));
    let mut text = String::new();
    for (name, value) in &pairs {
        text += &format!("{name}={value}\n");
    }
    let from_file = parse_dotenv(&text).unwrap();
    let from_request = ApplicationEnv(pairs.into_iter().collect());
    for app in [from_file, from_request] {
        let env = resolve_environment(
            Some(1),
            &app,
            &[],
            &FrozenSkillSnapshot::empty(),
            runtime.to_vec(),
        );
        assert_eq!(env.unwrap().len(), 7);
    }
    assert_eq!(
        parse_dotenv(&format!("{}x", text.trim_end())).unwrap_err(),
        "runtime_env_limit: at most 64 variables and 8192 bytes as JSON"
    );

    let layers: Vec<_> = (0..128)
        .map(|i| SkillEnvLayer::Inline {
            name: format!("s{i}"),
            env: ApplicationEnv::default(),
        })
        .collect();
    resolve(&ApplicationEnv::default(), &layers).unwrap();
    let mut too_many = layers;
    too_many.push(SkillEnvLayer::Inline {
        name: "extra".into(),
        env: ApplicationEnv::default(),
    });
    assert_eq!(
        resolve(&ApplicationEnv::default(), &too_many)
            .unwrap_err()
            .code,
        ErrorCode::RuntimeEnvLimit
    );
}

#[test]
fn private_global_snapshot_pins_skill_hash_not_secret_revision() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("sample")).unwrap();
    std::fs::write(
        root.path().join("sample/SKILL.md"),
        "# Sample\nUseful prose.",
    )
    .unwrap();
    std::fs::write(root.path().join("sample/.env"), "API_KEY=frozen").unwrap();
    let frozen = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    let hash = frozen.snapshot().skills[0].sha256.clone();
    let layers = [SkillEnvLayer::RuntimeGlobal {
        name: "sample".into(),
        skill_sha256: hash,
    }];
    std::fs::write(root.path().join("sample/.env"), "API_KEY=rotated").unwrap();
    let get = |skills: &FrozenSkillSnapshot| {
        resolve_environment(Some(1), &ApplicationEnv::default(), &layers, skills, vec![]).unwrap()
    };
    assert_eq!(get(&frozen), vec![("API_KEY".into(), "frozen".into())]);
    assert_eq!(
        get(&FrozenSkillSnapshot::load(Some(root.path())).unwrap()),
        vec![("API_KEY".into(), "rotated".into())]
    );
    std::fs::write(
        root.path().join("sample/SKILL.md"),
        "# Sample\nChanged prose.",
    )
    .unwrap();
    let changed = FrozenSkillSnapshot::load(Some(root.path())).unwrap();
    assert!(
        resolve_environment(
            Some(1),
            &ApplicationEnv::default(),
            &layers,
            &changed,
            vec![]
        )
        .is_err()
    );
}
