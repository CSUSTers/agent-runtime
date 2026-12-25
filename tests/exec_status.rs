use agent_runtime::exec::{
    EXEC_STARTUP_TIMEOUT, ExecInitStage, ExecStartupChannelError, ExecStartupOutcome,
    ExecStatusRecord, await_exec_status,
};
use std::time::Duration;
use tokio::io::{AsyncWriteExt as _, duplex};

#[tokio::test]
async fn helper_status_requires_ready_before_clean_eof_and_accepts_failures() {
    let mut empty = tokio::io::empty();
    assert!(matches!(
        await_exec_status(&mut empty, EXEC_STARTUP_TIMEOUT).await,
        Err(ExecStartupChannelError::PrematureExit)
    ));
    let mut reader = &[1, 2, 0, 0][..];
    assert_eq!(
        await_exec_status(&mut reader, Duration::from_millis(50))
            .await
            .unwrap(),
        ExecStartupOutcome::TargetExecSucceeded
    );
    let mut reader = &[1, 2, 0, 0, 1, 1, 10, 2][..];
    assert_eq!(
        await_exec_status(&mut reader, EXEC_STARTUP_TIMEOUT)
            .await
            .unwrap(),
        ExecStartupOutcome::HelperFailed(ExecStatusRecord {
            stage: ExecInitStage::TargetExec,
            errno: 2,
        })
    );

    for stage in ExecInitStage::ALL {
        let record = ExecStatusRecord { stage, errno: 13 };
        let (mut writer, mut reader) = duplex(64);
        writer.write_all(&record.encode()).await.unwrap();
        drop(writer);
        assert_eq!(
            await_exec_status(&mut reader, Duration::from_millis(50))
                .await
                .unwrap(),
            ExecStartupOutcome::HelperFailed(record)
        );
    }
}

#[tokio::test]
async fn helper_status_rejects_malformed_truncated_multiple_and_timeout() {
    let record = ExecStatusRecord {
        stage: ExecInitStage::ConfigRead,
        errno: 0,
    }
    .encode();
    for payload in [
        vec![0xa7],
        vec![1, 2, 0, 1],
        vec![1, 2, 0, 0, 1, 1, 10],
        vec![1, 2, 0, 0, 1, 2, 0, 0],
        vec![1, 2, 0, 0, 1, 1, 9, 0],
        vec![1, 2, 0, 0, 1, 1, 10, 0, 0],
        vec![1, 1, 3, 0, 1, 1, 10, 0],
        record[..3].to_vec(),
        [record.as_slice(), &[0]].concat(),
    ] {
        let (mut writer, mut reader) = duplex(64);
        writer.write_all(&payload).await.unwrap();
        drop(writer);
        assert!(matches!(
            await_exec_status(&mut reader, Duration::from_millis(50)).await,
            Err(ExecStartupChannelError::Malformed)
        ));
    }

    let (mut writer, mut reader) = duplex(64);
    writer.write_all(&[1, 2, 0, 0]).await.unwrap();
    let error = await_exec_status(&mut reader, Duration::from_millis(10))
        .await
        .unwrap_err();
    assert!(matches!(error, ExecStartupChannelError::Timeout));
}
