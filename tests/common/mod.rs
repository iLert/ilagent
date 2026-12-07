//! Helpers shared by the integration test binaries.

use std::time::Duration;

use rdkafka::admin::{AdminClient, AdminOptions, NewTopic, TopicReplication};
use rdkafka::client::DefaultClientContext;
use rdkafka::config::ClientConfig;
use rdkafka::error::RDKafkaErrorCode;

/// Creates `topics`, retrying while the freshly started broker is not yet
/// answering admin requests. "Already exists" counts as success, since an
/// earlier attempt may have gone through without its response arriving.
pub async fn create_topics(broker: &str, topics: &[&str]) {
    let admin: AdminClient<DefaultClientContext> = ClientConfig::new()
        .set("bootstrap.servers", broker)
        .create()
        .expect("admin client creation failed");
    let new_topics: Vec<NewTopic> = topics
        .iter()
        .map(|t| NewTopic::new(t, 1, TopicReplication::Fixed(1)))
        .collect();
    let opts = AdminOptions::new()
        .request_timeout(Some(Duration::from_secs(10)))
        .operation_timeout(Some(Duration::from_secs(10)));

    let started = std::time::Instant::now();
    loop {
        let last_error = match admin.create_topics(&new_topics, &opts).await {
            Ok(results) => {
                let failed: Vec<_> = results
                    .into_iter()
                    .filter_map(Result::err)
                    .filter(|(_, code)| *code != RDKafkaErrorCode::TopicAlreadyExists)
                    .collect();
                if failed.is_empty() {
                    return;
                }
                format!("{:?}", failed)
            }
            Err(e) => e.to_string(),
        };
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "creating topics {:?} kept failing, last error: {}",
            topics,
            last_error
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
