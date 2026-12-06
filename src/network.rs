use std::{fmt, str::FromStr};

use alloy::primitives::BlockTimestamp;
use anyhow::anyhow;

#[derive(Debug, Clone, Copy)]
pub enum EVMNetworkName {
    Mainnet,
    Goerli,
    Sepolia,
    Holesky,
    Hoodi,
    Gnosis,
    Chiado,
}

#[derive(Debug, Clone, Copy)]
pub enum NetworkName {
    Preset(EVMNetworkName),
    Devnet,
}

#[derive(Debug, Clone, Copy)]
pub struct Network {
    pub name: NetworkName,
    pub chain_id: u64,
    pub dencun_fork_slot: u32,
    pub epoch: u32,
    /// The activation times of the forks of the network, as Unix times in seconds. Each one is a
    /// block time boundary (see `slots_processor::block_time_boundaries`). Blobscan refuses a
    /// boundary at a time that is not a full hour or a fork activation time of its chain. Thus
    /// this list must have only the forks that Blobscan knows for the chain (`@blobscan/chains`).
    pub fork_activation_times: &'static [BlockTimestamp],
}

// The activation times of the forks that change the blob parameters: Dencun, Pectra, BPO1 and
// BPO2. They are the same as the `activationDate` values of `@blobscan/chains`.
const MAINNET_FORK_ACTIVATION_TIMES: [BlockTimestamp; 4] =
    [1710338135, 1746612311, 1765290071, 1767747671];
const SEPOLIA_FORK_ACTIVATION_TIMES: [BlockTimestamp; 4] =
    [1706655072, 1741159776, 1761017184, 1761607008];
const HOODI_FORK_ACTIVATION_TIMES: [BlockTimestamp; 4] =
    [1742213400, 1742999832, 1762365720, 1762955544];
const GNOSIS_FORK_ACTIVATION_TIMES: [BlockTimestamp; 2] = [1710181820, 1746021820];

impl Network {
    /// Construct a `Network` from a known network with baked-in params.
    pub fn new(name: EVMNetworkName) -> Self {
        match name {
            EVMNetworkName::Mainnet => Network {
                name: name.into(),
                chain_id: 1,
                dencun_fork_slot: 8_626_176, // epoch 269_568
                epoch: 269_568,
                fork_activation_times: &MAINNET_FORK_ACTIVATION_TIMES,
            },
            EVMNetworkName::Goerli => Network {
                name: name.into(),
                chain_id: 5,
                dencun_fork_slot: 7_413_760, // epoch 231_680
                epoch: 231_680,
                fork_activation_times: &[],
            },
            EVMNetworkName::Sepolia => Network {
                name: name.into(),
                chain_id: 11155111,
                dencun_fork_slot: 4_243_456, // epoch 132_608
                epoch: 132_608,
                fork_activation_times: &SEPOLIA_FORK_ACTIVATION_TIMES,
            },
            EVMNetworkName::Holesky => Network {
                name: name.into(),
                chain_id: 17000,
                dencun_fork_slot: 950_272, // epoch 29_696
                epoch: 29_696,
                fork_activation_times: &[],
            },
            EVMNetworkName::Hoodi => Network {
                name: name.into(),
                chain_id: 560_048,
                dencun_fork_slot: 0,
                epoch: 0,
                fork_activation_times: &HOODI_FORK_ACTIVATION_TIMES,
            },
            EVMNetworkName::Gnosis => Network {
                name: name.into(),
                chain_id: 100,
                dencun_fork_slot: 14_237_696, // epoch 889_856
                epoch: 889_856,
                fork_activation_times: &GNOSIS_FORK_ACTIVATION_TIMES,
            },
            EVMNetworkName::Chiado => Network {
                name: name.into(),
                chain_id: 10_200,
                dencun_fork_slot: 8_265_728, // epoch 516_608
                epoch: 516_608,
                fork_activation_times: &[],
            },
        }
    }

    /// Construct a custom devnet with your own parameters.
    pub fn new_devnet(chain_id: u64, dencun_fork_slot: u32, epoch: u32) -> Self {
        Network {
            name: NetworkName::Devnet,
            chain_id,
            dencun_fork_slot,
            epoch,
            fork_activation_times: &[],
        }
    }
}

impl From<EVMNetworkName> for NetworkName {
    fn from(value: EVMNetworkName) -> Self {
        NetworkName::Preset(value)
    }
}

impl fmt::Display for EVMNetworkName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            EVMNetworkName::Mainnet => "mainnet",
            EVMNetworkName::Goerli => "goerli",
            EVMNetworkName::Sepolia => "sepolia",
            EVMNetworkName::Holesky => "holesky",
            EVMNetworkName::Hoodi => "hoodi",
            EVMNetworkName::Gnosis => "gnosis",
            EVMNetworkName::Chiado => "chiado",
        };
        write!(f, "{}", s)
    }
}

impl fmt::Display for NetworkName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetworkName::Preset(net) => net.fmt(f),
            NetworkName::Devnet => write!(f, "devnet"),
        }
    }
}

impl FromStr for NetworkName {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, anyhow::Error> {
        let network = match s.to_lowercase().as_str() {
            "mainnet" => EVMNetworkName::Mainnet.into(),
            "goerli" => EVMNetworkName::Goerli.into(),
            "gnosis" => EVMNetworkName::Gnosis.into(),
            "sepolia" => EVMNetworkName::Sepolia.into(),
            "holesky" => EVMNetworkName::Holesky.into(),
            "hoodi" => EVMNetworkName::Hoodi.into(),
            "chiado" => EVMNetworkName::Chiado.into(),
            "devnet" => NetworkName::Devnet,
            unknown_network => {
                return Err(anyhow!("{unknown_network} not supported"));
            }
        };

        Ok(network)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::DateTime;
    use serde::Deserialize;

    use super::{EVMNetworkName, Network};

    /// The URL of the fork list of Blobscan (`chain_forks.json`, made from `@blobscan/chains`)
    /// at the Blobscan git ref `BLOBSCAN_REF`. The default ref is `master`.
    fn chain_forks_url() -> String {
        let blobscan_ref = std::env::var("BLOBSCAN_REF")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "master".to_string());

        format!("https://raw.githubusercontent.com/Blobscan/blobscan/{blobscan_ref}/apps/dagster/src/analytics/defs/chain_forks.json")
    }

    /// All the preset networks. When you add a network, add it here too.
    const PRESET_NETWORKS: [EVMNetworkName; 7] = [
        EVMNetworkName::Mainnet,
        EVMNetworkName::Goerli,
        EVMNetworkName::Sepolia,
        EVMNetworkName::Holesky,
        EVMNetworkName::Hoodi,
        EVMNetworkName::Gnosis,
        EVMNetworkName::Chiado,
    ];

    #[derive(Deserialize)]
    struct ChainForks {
        forks: Vec<Fork>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Fork {
        activation_date: String,
    }

    /// Blobscan refuses a fork activation time that it does not know, and it gives NULL metrics
    /// at a fork that the indexer does not know. This test makes sure that the two lists are the
    /// same. It downloads the list, so it does not run by default. CI runs it with `--ignored`.
    #[tokio::test]
    #[ignore = "downloads chain_forks.json from the Blobscan repository"]
    async fn fork_activation_times_match_blobscan() {
        let url = chain_forks_url();
        let chain_forks = reqwest::get(&url)
            .await
            .and_then(|response| response.error_for_status())
            .unwrap_or_else(|error| panic!("Failed to download '{url}': {error}"))
            .json::<HashMap<String, ChainForks>>()
            .await
            .unwrap_or_else(|error| panic!("Failed to read '{url}': {error}"));

        let mismatches = PRESET_NETWORKS
            .into_iter()
            .filter_map(|name| {
                let network = Network::new(name);
                // A chain that Blobscan does not know gets only the full hours.
                let expected = chain_forks
                    .get(&network.chain_id.to_string())
                    .map(|chain| {
                        chain
                            .forks
                            .iter()
                            .map(|fork| {
                                DateTime::parse_from_rfc3339(&fork.activation_date)
                                    .unwrap_or_else(|error| {
                                        panic!(
                                            "Bad activation date '{}': {error}",
                                            fork.activation_date
                                        )
                                    })
                                    .timestamp() as u64
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                (network.fork_activation_times != expected.as_slice()).then(|| {
                    format!(
                        "{name} (chain {}): the indexer has {:?}, Blobscan has {expected:?}",
                        network.chain_id, network.fork_activation_times
                    )
                })
            })
            .collect::<Vec<_>>();

        assert!(
            mismatches.is_empty(),
            "The fork activation times in src/network.rs are not the same as in {url}:\n{}",
            mismatches.join("\n")
        );
    }
}
