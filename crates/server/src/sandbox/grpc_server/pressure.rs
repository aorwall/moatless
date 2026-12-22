//! What a sandbox reports about running short of memory or workspace disk.

use chrono::{DateTime, Utc};
use tonic::{Request, Response, Status};
use tracing::warn;

use moatless_types::sandbox::{ResourcePressure, SandboxPressure};
use sandbox_proto::{ReportResourcePressureRequest, ReportResourcePressureResponse};

use super::state::BackendSandboxServiceImpl;

pub(super) async fn report_resource_pressure(
    service: &BackendSandboxServiceImpl,
    request: Request<ReportResourcePressureRequest>,
) -> Result<Response<ReportResourcePressureResponse>, Status> {
    let task_id = request.get_ref().task_id.clone();
    service.authorizer.authorize(&request, &task_id).await?;
    let pressure = pressure(&request.into_inner())?;

    let sandboxes = service
        .handlers
        .as_ref()
        .map(|h| h.sandboxes.clone())
        .ok_or_else(|| Status::failed_precondition("Database not configured"))?;
    sandboxes
        .record_pressure(&task_id, &pressure)
        .await
        .map_err(|error| {
            warn!(task_id, %error, "failed to record the sandbox pressure");
            Status::internal("Failed to record the sandbox pressure")
        })?;
    Ok(Response::new(ReportResourcePressureResponse {}))
}

fn pressure(report: &ReportResourcePressureRequest) -> Result<SandboxPressure, Status> {
    let resource = |reported: Option<&sandbox_proto::ResourcePressure>| {
        reported
            .map(|reported| {
                // The client's contract holds both as non-negative integers,
                // and one it cannot decode ends its whole config stream.
                if reported.used_bytes < 0 || reported.limit_bytes <= 0 {
                    return Err(Status::invalid_argument("byte counts out of range"));
                }
                Ok(ResourcePressure {
                    since: time(reported.since_unix_ms)?,
                    used_bytes: reported.used_bytes,
                    limit_bytes: reported.limit_bytes,
                })
            })
            .transpose()
    };
    Ok(SandboxPressure {
        memory: resource(report.memory.as_ref())?,
        oom_killed_at: report.oom_killed_at_unix_ms.map(time).transpose()?,
        disk: resource(report.disk.as_ref())?,
    })
}

fn time(unix_ms: i64) -> Result<DateTime<Utc>, Status> {
    DateTime::from_timestamp_millis(unix_ms)
        .filter(|at| at.timestamp_millis() >= 0)
        .ok_or_else(|| Status::invalid_argument("time out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(used_bytes: i64, limit_bytes: i64) -> sandbox_proto::ResourcePressure {
        sandbox_proto::ResourcePressure {
            since_unix_ms: 1_000,
            used_bytes,
            limit_bytes,
        }
    }

    #[test]
    fn an_unset_resource_is_calm_and_a_set_one_keeps_its_numbers() {
        let calm = pressure(&ReportResourcePressureRequest::default()).expect("valid");
        assert!(calm.is_calm());

        let disk = pressure(&ReportResourcePressureRequest {
            disk: Some(near(95, 100)),
            ..Default::default()
        })
        .expect("valid");
        assert_eq!(disk.memory, None);
        let disk = disk.disk.expect("disk");
        assert_eq!((disk.used_bytes, disk.limit_bytes), (95, 100));
        assert_eq!(disk.since.timestamp_millis(), 1_000);
    }

    #[test]
    fn numbers_the_client_cannot_decode_are_refused() {
        for memory in [near(-1, 100), near(1, 0)] {
            let refused = pressure(&ReportResourcePressureRequest {
                memory: Some(memory),
                ..Default::default()
            });
            assert_eq!(
                refused.expect_err("refused").code(),
                tonic::Code::InvalidArgument
            );
        }
    }
}
