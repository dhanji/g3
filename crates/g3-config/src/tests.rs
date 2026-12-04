#[cfg(test)]
mod tests {
    use crate::Config;
    use std::fs;
    use tempfile::TempDir;

    /// `[providers.openai.X].effort` is optional (configs without it still
    /// load) and parses when present. Validation happens at provider
    /// registration (g3-core), where the value meets the API's list.
    #[test]
    fn openai_effort_is_optional_and_parses() {
        let without: crate::OpenAIConfig = toml::from_str("api_key = \"k\"\nmodel = \"m\"\n").unwrap();
        assert_eq!(without.effort, None);
        let with: crate::OpenAIConfig =
            toml::from_str("api_key = \"k\"\nmodel = \"m\"\neffort = \"high\"\n").unwrap();
        assert_eq!(with.effort.as_deref(), Some("high"));
    }

    fn test_config_footer() -> &'static str {
        r#"
[computer_control]
enabled = false
require_confirmation = true
max_actions_per_second = 10

[webdriver]
enabled = false
safari_port = 4444
"#
    }

    #[test]
    fn test_coach_player_providers() {
        // Create a temporary directory for the test config
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        // Write a test configuration with coach and player providers (new format)
        let config_content = format!(r#"
[providers]
default_provider = "openai.default"
coach = "anthropic.default"
player = "openai.local"

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[providers.anthropic.default]
api_key = "test-key"
model = "claude-3"

[providers.openai.local]
api_key = "local-key"
model = "local-model"

[agent]
fallback_default_max_tokens = 32000
enable_streaming = true
timeout_seconds = 60
auto_compact = true
max_retry_attempts = 3
autonomous_max_retry_attempts = 6
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        // Load the configuration
        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();

        // Test that the providers are correctly identified
        assert_eq!(config.providers.default_provider, "openai.default");
        assert_eq!(config.get_coach_provider(), "anthropic.default");
        assert_eq!(config.get_player_provider(), "openai.local");

        // Test creating coach config
        let coach_config = config.for_coach().unwrap();
        assert_eq!(coach_config.providers.default_provider, "anthropic.default");

        // Test creating player config
        let player_config = config.for_player().unwrap();
        assert_eq!(player_config.providers.default_provider, "openai.local");
    }

    #[test]
    fn test_coach_player_fallback_to_default() {
        // Create a temporary directory for the test config
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        // Write a test configuration WITHOUT coach and player providers (new format)
        let config_content = format!(r#"
[providers]
default_provider = "openai.default"

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[agent]
fallback_default_max_tokens = 32000
enable_streaming = true
timeout_seconds = 60
auto_compact = true
max_retry_attempts = 3
autonomous_max_retry_attempts = 6
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        // Load the configuration
        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();

        // Test that coach and player fall back to default provider
        assert_eq!(config.get_coach_provider(), "openai.default");
        assert_eq!(config.get_player_provider(), "openai.default");

        // Test creating coach config (should use default)
        let coach_config = config.for_coach().unwrap();
        assert_eq!(coach_config.providers.default_provider, "openai.default");

        // Test creating player config (should use default)
        let player_config = config.for_player().unwrap();
        assert_eq!(player_config.providers.default_provider, "openai.default");
    }

    #[test]
    fn test_invalid_provider_error() {
        // Create a temporary directory for the test config
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        // Write a test configuration with an unconfigured provider (new format)
        let config_content = format!(r#"
[providers]
default_provider = "openai.default"
coach = "openai.missing"  # not configured

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[agent]
fallback_default_max_tokens = 32000
enable_streaming = true
timeout_seconds = 60
auto_compact = true
max_retry_attempts = 3
autonomous_max_retry_attempts = 6
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        // Load the configuration
        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();

        // Test that trying to create a coach config with unconfigured provider fails
        let result = config.for_coach();
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("not found") || err_msg.contains("not configured"), 
            "Expected error message to contain 'not found' or 'not configured', got: {}", err_msg);
    }

    #[test]
    fn test_old_format_detection() {
        // Create a temporary directory for the test config
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        // Write a test configuration with OLD format (api_key directly under [providers.anthropic])
        let config_content = format!(r#"
[providers]
default_provider = "anthropic"

[providers.anthropic]
api_key = "test-key"
model = "claude-3"

[agent]
fallback_default_max_tokens = 32000
enable_streaming = true
timeout_seconds = 60
auto_compact = true
max_retry_attempts = 3
autonomous_max_retry_attempts = 6
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        // Loading should fail with old format error
        let result = Config::load(Some(config_path.to_str().unwrap()));
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("old format") || err_msg.contains("no longer supported"),
            "Expected error about old format, got: {}", err_msg);
    }

    #[test]
    fn test_planner_provider() {
        // Create a temporary directory for the test config
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        // Write a test configuration with planner provider (new format)
        let config_content = format!(r#"
[providers]
default_provider = "openai.default"
planner = "anthropic.planner"

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[providers.anthropic.planner]
api_key = "test-key"
model = "claude-opus"
thinking_budget_tokens = 16000

[agent]
fallback_default_max_tokens = 32000
enable_streaming = true
timeout_seconds = 60
auto_compact = true
max_retry_attempts = 3
autonomous_max_retry_attempts = 6
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        // Load the configuration
        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();

        // Test that the planner provider is correctly identified
        assert_eq!(config.get_planner_provider(), "anthropic.planner");

        // Test creating planner config
        let planner_config = config.for_planner().unwrap();
        assert_eq!(planner_config.providers.default_provider, "anthropic.planner");
    }

    #[test]
    fn test_planner_fallback_to_default() {
        // Create a temporary directory for the test config
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        // Write a test configuration WITHOUT planner provider
        let config_content = format!(r#"
[providers]
default_provider = "openai.default"

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[agent]
fallback_default_max_tokens = 32000
enable_streaming = true
timeout_seconds = 60
auto_compact = true
max_retry_attempts = 3
autonomous_max_retry_attempts = 6
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        // Load the configuration
        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();

        // Test that planner falls back to default provider
        assert_eq!(config.get_planner_provider(), "openai.default");
    }

    /// A config that predates `compaction_threshold_percent` must still load,
    /// defaulting to 80. Regression guard: if this deserialized to 0.0,
    /// every session would compact immediately.
    #[test]
    fn test_compaction_threshold_defaults_when_absent() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        let config_content = format!(r#"
[providers]
default_provider = "openai.default"

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[agent]
fallback_default_max_tokens = 32000
auto_compact = true
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();
        assert_eq!(config.agent.compaction_threshold_percent, 80.0);
    }

    /// A config file written before `fallback_model` existed must still load.
    /// This is the whole point of `#[serde(default)]` on the field — without it
    /// every existing g3 install would fail to start after the upgrade.
    #[test]
    fn test_fallback_model_absent_deserializes_as_none() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        let config_content = format!(r#"
[providers]
default_provider = "openai.default"

[providers.openai.default]
api_key = "test-token"
model = "test-model"
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();
        assert_eq!(
            config.providers.fallback_model, None,
            "absent fallback_model must disable the feature, not default it on"
        );
    }

    /// It can also be set persistently in the config file, not only via the flag.
    #[test]
    fn test_fallback_model_is_read_from_config() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        let config_content = format!(r#"
[providers]
default_provider = "anthropic.default"
fallback_model = "claude-opus-4-8"

[providers.anthropic.default]
api_key = "test-key"
model = "claude-opus-5"
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();
        assert_eq!(
            config.providers.fallback_model.as_deref(),
            Some("claude-opus-4-8")
        );
    }

    #[test]
    fn test_compaction_threshold_is_read_from_config() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test_config.toml");

        let config_content = format!(r#"
[providers]
default_provider = "openai.default"

[providers.openai.default]
api_key = "test-token"
model = "test-model"

[agent]
max_context_length = 1000000
compaction_threshold_percent = 60.0
{}"#, test_config_footer());

        fs::write(&config_path, config_content).unwrap();

        let config = Config::load(Some(config_path.to_str().unwrap())).unwrap();
        assert_eq!(config.agent.compaction_threshold_percent, 60.0);
        assert_eq!(config.agent.max_context_length, Some(1_000_000));
    }

    /// The removed `databricks` / `embedded` providers must not brick an
    /// existing config.toml that still carries their tables (butler's does).
    #[test]
    fn test_legacy_removed_provider_tables_still_load() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("legacy.toml");
        fs::write(&config_path, format!(r#"
[providers]
default_provider = "anthropic.default"

[providers.anthropic.default]
api_key = "k"
model = "claude-opus-5-5"
effort = "high"

[providers.embedded.qwen3-big]
model_path = "~/.g3/models/q.gguf"
model_type = "qwen"
gpu_layers = 99

[providers.databricks.default]
host = "https://x.cloud.databricks.com"
model = "m"
{}"#, test_config_footer())).unwrap();
        let config = Config::load(Some(config_path.to_str().unwrap())).expect("legacy tables must be ignored, not fatal");
        assert_eq!(config.providers.default_provider, "anthropic.default");
        assert_eq!(config.providers.anthropic["default"].effort.as_deref(), Some("high"));
    }
}
