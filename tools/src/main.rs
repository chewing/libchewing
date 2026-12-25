use anyhow::Result;
use clap::Parser;

use crate::lm::PruningConfig;

mod dict;
mod dump;
mod flags;
mod info;
mod list;
mod lm;

fn main() -> Result<()> {
    env_logger::init();
    #[cfg(feature = "mangen")]
    {
        use clap::CommandFactory;
        if let Ok(_) = std::env::var("UPDATE_MANPAGE") {
            clap_mangen::generate_to(
                flags::ChewingCli::command(),
                std::env::args().nth(1).unwrap(),
            )?;
            return Ok(());
        }
    }
    let cli = flags::ChewingCli::parse();
    match cli.subcommand {
        flags::ChewingCliCmd::Info(args) => info::run(args)?,
        flags::ChewingCliCmd::List(args) => list::run(args)?,
        flags::ChewingCliCmd::Dump(args) => dump::run(args)?,
        flags::ChewingCliCmd::Dict(sub) => match sub {
            flags::Dict::CreateStaticDict(args) => {
                dict::create_static_dict(&args.records, &args.output)?
            }
            flags::Dict::CreateStringTable(args) => {
                dict::create_string_table(&args.records, &args.output)?
            }
        },
        flags::ChewingCliCmd::Lm(sub) => match sub {
            flags::Lm::Prepare(args) => {
                lm::prepare(&args.records)?;
            }
            flags::Lm::Eval(args) => {
                lm::eval(&args.search_path, &args.model_bin, args.alpha, args.verbose)?;
            }
            flags::Lm::Clean(args) => {
                lm::clean(&args.words_txt)?;
            }
            flags::Lm::Compile(args) => {
                lm::compile_lm(&args.lm_arpa, &args.words_txt, &args.output)?;
            }
            flags::Lm::Segment(args) => {
                lm::segment(&args.static_lm, &args.words_txt)?;
            }
            flags::Lm::Learn(args) => {
                let config = PruningConfig {
                    min_count: args.min_count,
                    keep_fraction: args.keep_fraction,
                };
                lm::learn_lm(&args.words_txt, &args.output, &config)?;
            }
        },
    }
    Ok(())
}
