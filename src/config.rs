use std::fs;

use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Config {
    pub(crate) listen_addr: String,
    pub(crate) health_check_interval_secs: u64,
    pub(crate) request_timeout_secs: u64,
    pub(crate) start_demo_backends: bool,
    pub(crate) backends: Vec<BackendConfig>,
    pub(crate) tcp: Option<TcpConfig>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct BackendConfig {
    pub(crate) name: String,
    pub(crate) url: String,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TcpConfig {
    pub(crate) listen_addr: String,
    pub(crate) connect_timeout_secs: u64,
    pub(crate) idle_timeout_secs: u64,
    pub(crate) max_connections: usize,
    pub(crate) max_connections_per_backend: usize,
    pub(crate) start_demo_backends: bool,
    pub(crate) backends: Vec<TcpBackendConfig>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TcpBackendConfig {
    pub(crate) name: String,
    pub(crate) address: String,
}

pub(crate) fn load_config(path: &str) -> Result<Config, Box<dyn std::error::Error>> {
    let raw_config = fs::read_to_string(path)?;
    Ok(toml::from_str(&raw_config)?)
}

pub(crate) fn validate_config(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    if config.backends.is_empty() {
        return Err("config must define at least one backend".into());
    }

    if config.health_check_interval_secs == 0 {
        return Err("health_check_interval_secs must be greater than 0".into());
    }

    if config.request_timeout_secs == 0 {
        return Err("request_timeout_secs must be greater than 0".into());
    }

    if let Some(tcp) = &config.tcp {
        if tcp.backends.is_empty() {
            return Err("tcp.backends must define at least one backend".into());
        }

        if tcp.connect_timeout_secs == 0 {
            return Err("tcp.connect_timeout_secs must be greater than 0".into());
        }

        if tcp.idle_timeout_secs == 0 {
            return Err("tcp.idle_timeout_secs must be greater than 0".into());
        }

        if tcp.max_connections == 0 {
            return Err("tcp.max_connections must be greater than 0".into());
        }

        if tcp.max_connections_per_backend == 0 {
            return Err("tcp.max_connections_per_backend must be greater than 0".into());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_backend(name: &str, port: u16) -> BackendConfig {
        BackendConfig {
            name: name.to_string(),
            url: format!("http://127.0.0.1:{port}"),
        }
    }

    fn test_config(backends: Vec<BackendConfig>) -> Config {
        Config {
            listen_addr: "127.0.0.1:8080".to_string(),
            health_check_interval_secs: 3,
            request_timeout_secs: 5,
            start_demo_backends: true,
            backends,
            tcp: None,
        }
    }

    #[test]
    fn validate_config_accepts_valid_config() {
        let config = test_config(vec![test_backend("Backend A", 3001)]);

        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn validate_config_rejects_empty_backend_list() {
        let config = test_config(vec![]);

        let err = validate_config(&config).unwrap_err().to_string();

        assert_eq!(err, "config must define at least one backend");
    }

    #[test]
    fn validate_config_rejects_zero_health_check_interval() {
        let mut config = test_config(vec![test_backend("Backend A", 3001)]);
        config.health_check_interval_secs = 0;

        let err = validate_config(&config).unwrap_err().to_string();

        assert_eq!(err, "health_check_interval_secs must be greater than 0");
    }

    #[test]
    fn validate_config_rejects_zero_request_timeout() {
        let mut config = test_config(vec![test_backend("Backend A", 3001)]);
        config.request_timeout_secs = 0;

        let err = validate_config(&config).unwrap_err().to_string();

        assert_eq!(err, "request_timeout_secs must be greater than 0");
    }
}
