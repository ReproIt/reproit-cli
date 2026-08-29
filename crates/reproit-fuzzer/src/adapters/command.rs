use std::{
    io::{Read as _, Write as _},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{Error, ErrorCode};

pub fn run(program: &str, arguments: &[String], timeout: Duration) -> Result<(), Error> {
    let (success, _) = run_inner(program, arguments, None, timeout, 0)?;
    if success {
        Ok(())
    } else {
        Err(Error::adapter("The target control operation failed."))
    }
}

pub fn run_with_input(
    program: &str,
    arguments: &[String],
    input: &[u8],
    timeout: Duration,
) -> Result<(), Error> {
    if input.len() > 1_048_576 {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The target control input exceeds its byte limit.",
        ));
    }
    let (success, _) = run_inner(program, arguments, Some(input), timeout, 0)?;
    if success {
        Ok(())
    } else {
        Err(Error::adapter("The target control operation failed."))
    }
}

pub fn output(
    program: &str,
    arguments: &[String],
    timeout: Duration,
    maximum_bytes: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let (success, output) = run_inner(program, arguments, None, timeout, maximum_bytes)?;
    Ok(success.then_some(output))
}

fn run_inner(
    program: &str,
    arguments: &[String],
    input: Option<&[u8]>,
    timeout: Duration,
    maximum_bytes: usize,
) -> Result<(bool, Vec<u8>), Error> {
    if timeout.is_zero() || maximum_bytes > 1_048_576 {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The target control operation limit is invalid.",
        ));
    }
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if maximum_bytes == 0 {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::new(ErrorCode::Bounds, "The command deadline overflowed."))?;
    let input_writer = if let Some(input) = input {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::adapter("The target control input is unavailable."))?;
        let input = input.to_vec();
        Some(thread::spawn(move || stdin.write_all(&input)))
    } else {
        None
    };
    let output_reader = child.stdout.take().map(|stdout| {
        thread::spawn(move || {
            let mut output = Vec::new();
            stdout
                .take(u64::try_from(maximum_bytes).unwrap_or(u64::MAX) + 1)
                .read_to_end(&mut output)?;
            Ok::<_, std::io::Error>(output)
        })
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(
                ErrorCode::Timeout,
                "The target control operation reached its time limit.",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    if let Some(writer) = input_writer {
        writer
            .join()
            .map_err(|_| Error::adapter("The target control input writer failed."))??;
    }
    let output = output_reader
        .map(|reader| {
            reader
                .join()
                .map_err(|_| Error::adapter("The target control output reader failed."))?
                .map_err(Error::from)
        })
        .transpose()?
        .unwrap_or_default();
    if output.len() > maximum_bytes {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The target control output exceeds its byte limit.",
        ));
    }
    Ok((status.success(), output))
}

#[cfg(test)]
mod tests {
    use std::{env, thread, time::Duration};

    use crate::ErrorCode;

    use super::{output, run};

    #[test]
    fn command_timeout_is_enforced() {
        let executable = env::current_exe().expect("test executable");
        let arguments = child_arguments("command_child_sleeps");
        let error = run(
            executable.to_str().expect("UTF-8 executable path"),
            &arguments,
            Duration::from_millis(50),
        )
        .expect_err("command timeout");
        assert_eq!(error.code, ErrorCode::Timeout);
    }

    #[test]
    fn command_output_is_bounded_while_the_process_runs() {
        let executable = env::current_exe().expect("test executable");
        let arguments = child_arguments("command_child_writes_output");
        let error = output(
            executable.to_str().expect("UTF-8 executable path"),
            &arguments,
            Duration::from_secs(5),
            128,
        )
        .expect_err("output byte limit");
        assert_eq!(error.code, ErrorCode::Bounds);
    }

    fn child_arguments(test_name: &str) -> Vec<String> {
        vec![
            "--exact".to_owned(),
            format!("adapters::command::tests::{test_name}"),
            "--ignored".to_owned(),
            "--nocapture".to_owned(),
        ]
    }

    #[test]
    #[ignore = "command subprocess fixture"]
    fn command_child_sleeps() {
        thread::sleep(Duration::from_secs(5));
    }

    #[test]
    #[ignore = "command subprocess fixture"]
    fn command_child_writes_output() {
        print!("{}", "x".repeat(256 * 1_024));
    }
}
