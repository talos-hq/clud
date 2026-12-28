from ci.banned_untyped_json import violations


def test_untyped_json_at_rust_edges_including_tests() -> None:
    source = b'''
        #[test]
        fn bad() {
            for e in log.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()) {
                assert_eq!(e["operation"], "messages_stream");
            }
            let event: Value = serde_json::from_slice(bytes).unwrap();
            let other = serde_json::from_reader::<_, Value>(r)?;
        }
        fn good() {
            // serde_json::from_str::<Value>(s)
            let event: Event = serde_json::from_str(line)?;
            let text = r#"serde_json::from_str::<Value>(s)"#;
            let typed = serde_json::from_slice::<Event>(bytes)?;
        }
    '''
    assert violations(source) == {"bad": 3}
