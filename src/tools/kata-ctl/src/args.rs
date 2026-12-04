// Copyright (c) 2022 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use thiserror::Error;

#[derive(Parser, Debug)]
#[clap(
    name = "kata-ctl",
    author,
    about = "Kata Containers control tool",
    arg_required_else_help = true
)]
pub struct KataCtlCli {
    #[clap(subcommand)]
    pub command: Option<Commands>,
    #[clap(short, long, value_enum, value_parser = parse_log_level)]
    /// Sets the minimum log level required for log messages to be displayed. Default is 'info'.
    /// Valid values are: trace, debug, info, warning, error, critical
    pub log_level: Option<slog::Level>,
    #[clap(short, long, action)]
    /// If enabled, log messages will be JSON formatted for easier machine parsing
    pub json_logging: bool,

    /// If specified, display a list of config file locations.
    #[clap(long, action)]
    pub show_default_config_paths: bool,
}

fn parse_log_level(arg: &str) -> Result<slog::Level, String> {
    match arg {
        "trace" => Ok(slog::Level::Trace),
        "debug" => Ok(slog::Level::Debug),
        "info" => Ok(slog::Level::Info),
        "warning" => Ok(slog::Level::Warning),
        "error" => Ok(slog::Level::Error),
        "critical" => Ok(slog::Level::Critical),
        _ => Err("Must be one of [trace, debug, info, warning, error, critical]".to_string()),
    }
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Test if system can run Kata Containers
    Check(CheckArgument),

    /// Copy files and directories between the host and a guest VM
    Cp(CpArguments),

    /// Directly assign a volume to Kata Containers to manage
    DirectVolume(DirectVolumeCommand),

    /// Display settings
    Env(EnvArgument),

    /// Enter into guest VM by debug console, or run a single command there
    Exec(ExecArguments),

    /// Manage VM factory
    Factory(FactoryArgs),

    /// Manage guest VM iptables
    Iptables(IptablesCommand),

    /// Gather metrics associated with infrastructure used to run a sandbox
    Metrics(MetricsCommand),

    /// Start a monitor to get metrics of Kata Containers
    Monitor(MonitorArgument),

    /// Display version details
    Version,

    /// Parse Logs and output in various formats
    LogParser(LogParser),
}

#[derive(Debug, Args, Error)]
#[error("Argument is not valid: {command:?}")]
pub struct CheckArgument {
    #[clap(subcommand)]
    pub command: CheckSubCommand,
}

#[derive(Debug, Subcommand)]
pub enum CheckSubCommand {
    /// Run all checks
    All,

    /// Run all checks but excluding network checks.
    NoNetworkChecks,

    /// Only compare the current and latest available versions
    CheckVersionOnly,

    /// List official release packages
    OnlyListReleases,

    /// List all official and pre-release packages
    IncludeAllReleases,

    /// List all available checks
    List,
}

#[derive(Parser, Debug)]
pub struct FactoryArgs {
    /// Use an explicit runtime configuration for this template.
    #[arg(long, global = true)]
    pub config: Option<std::path::PathBuf>,

    /// Effective vCPUs for this pool template, including guest overhead.
    #[arg(long = "cpus", value_name = "CPUS", global = true)]
    pub cpus_override: Option<f32>,

    /// Effective memory in MiB for this pool template, including guest overhead.
    #[arg(long = "memory-mib", value_name = "MEMORY_MIB", global = true, value_parser = clap::value_parser!(u32).range(1..))]
    pub memory_override_mib: Option<u32>,

    #[command(subcommand)]
    pub command: FactorySubCommand,
}

#[derive(Subcommand, Debug)]
pub enum FactorySubCommand {
    /// Initialize a VM factory based on kata-runtime configuration
    Init,

    /// Destroy the VM factory
    Destroy,

    /// Query the status of VM factory
    Status,
}

#[derive(Debug, Args)]
pub struct EnvArgument {
    /// Format output as JSON
    #[arg(long)]
    pub json: bool,
    /// File to write env output to
    #[arg(short = 'f', long = "file")]
    pub file: Option<String>,
}
#[derive(Debug, Args)]
pub struct MetricsCommand {
    #[clap(subcommand)]
    pub metrics_cmd: MetricsSubCommand,
}

#[derive(Debug, Subcommand)]
pub enum MetricsSubCommand {
    /// Arguments for metrics
    MetricsArgs,
}

// #[derive(Parser, Debug)]
#[derive(Debug, Args)]
pub struct IptablesCommand {
    #[clap(subcommand)]
    pub iptables: IpTablesArguments,
}

#[derive(Debug, Subcommand)]
pub enum IpTablesArguments {
    /// Configure iptables
    Metrics,
}

#[derive(Debug, Args)]
pub struct MonitorArgument {
    /// The address to listen on for HTTP requests. (default "127.0.0.1:8090")
    pub address: Option<String>,
}

#[derive(Debug, Args)]
pub struct DirectVolumeCommand {
    #[clap(subcommand)]
    pub directvol_cmd: DirectVolSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum DirectVolSubcommand {
    /// Add a direct assigned block volume device to the Kata Containers runtime
    Add(DirectVolAddArgs),

    /// Remove a direct assigned block volume device from the Kata Containers runtime
    Remove(DirectVolRemoveArgs),

    /// Get the filesystem stat of a direct assigned volume
    Stats(DirectVolStatsArgs),

    /// Resize a direct assigned block volume
    Resize(DirectVolResizeArgs),
}

#[derive(Debug, Args)]
pub struct DirectVolAddArgs {
    pub volume_path: String,
    pub mount_info: String,
}

#[derive(Debug, Args)]
pub struct DirectVolRemoveArgs {
    pub volume_path: String,
}

#[derive(Debug, Args)]
pub struct DirectVolStatsArgs {
    pub volume_path: String,
    /// Sandbox ID or unique prefix; overrides discovery from the volume directory.
    #[arg(long)]
    pub sandbox_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct DirectVolResizeArgs {
    pub volume_path: String,
    pub resize_size: u64,
    /// Sandbox ID or unique prefix; overrides discovery from the volume directory.
    #[arg(long)]
    pub sandbox_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct ExecArguments {
    /// pod sandbox ID.
    pub sandbox_id: String,
    #[clap(short = 'p', long = "kata-debug-port", default_value_t = 1026)]
    /// kata debug console vport same as configuration, default is 1026.
    pub vport: u32,
    #[clap(last = true)]
    /// Command to run in the guest, e.g. `kata-ctl exec <sandbox-id> -- ls -l /`.
    /// Without one, a terminal is attached to the console shell instead. The
    /// debug console carries a single stream, so the command's stderr arrives
    /// interleaved on stdout; kata-ctl exits with the command's exit status.
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
#[clap(
    after_help = "Copies travel over the agent debug console, so the sandbox has to have been \
started with it enabled, and the guest needs the devkit extension for the \
shell, tar and base64 a copy drives there. A kata-<shim>-devkit RuntimeClass \
gives you both.

EXAMPLES:
    kata-ctl cp ./tool <sandbox-id>:/tmp/tool
    kata-ctl cp <sandbox-id>:/var/log ./guest-logs"
)]
pub struct CpArguments {
    /// Source: either a host path, or <sandbox-id>:<absolute-guest-path>.
    pub src: String,
    /// Destination: either a host path, or <sandbox-id>:<absolute-guest-path>.
    /// An existing directory is copied into, anything else names the copy.
    pub dst: String,
    #[clap(short = 'p', long = "kata-debug-port", default_value_t = 1026)]
    /// kata debug console vport same as configuration, default is 1026.
    pub vport: u32,
}

#[derive(Args, Debug)]
#[command(name="kata-log-parser", author="Gabriel Venberg", version, about, long_about = None)]
pub struct LogParser {
    pub input_file: Vec<PathBuf>,

    #[arg(short, long)]
    pub output_file: Option<PathBuf>,

    #[arg(short, long, help = "check log files and only display output on error")]
    pub check_only: bool,

    #[arg(long, help = "error if any files are empty")]
    pub error_if_file_empty: bool,

    #[arg(long, help = "error if all logfiles are empty")]
    pub error_if_no_records: bool,

    #[arg(
        long,
        help = "do not make an error for lines with no pid, source, name, or level"
    )]
    pub ignore_missing_fields: bool,

    #[arg(
        short,
        long,
        help = "suppress warning messages that would otherwise go to stderr."
    )]
    pub quiet: bool,

    #[arg(
        short,
        long,
        help = "do not tolerate misformed agent messages (may be caused by non-Kata Containers log lines)"
    )]
    pub strict: bool,

    #[arg(long, value_enum, default_value_t = LogOutputFormat::Json, help="set the output format")]
    pub output_format: LogOutputFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum LogOutputFormat {
    Csv,
    Json,
    Ron,
    Text,
    Toml,
    Xml,
    Yaml,
}
