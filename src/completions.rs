use std::io::{self, Write};

use anyhow::Result;
use clap::{Command, ValueEnum};

#[derive(Clone, Copy, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

fn contexts(command: &Command, path: String, result: &mut Vec<(String, Vec<String>)>) {
    let mut candidates = command
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .map(|command| command.get_name().to_owned())
        .collect::<Vec<_>>();
    for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
        if let Some(long) = arg.get_long() {
            candidates.push(format!("--{long}"));
        } else if let Some(values) = arg.get_value_parser().possible_values() {
            candidates.extend(
                values
                    .filter(|value| !value.is_hide_set())
                    .map(|value| value.get_name().to_owned()),
            );
        }
    }
    result.push((path.clone(), candidates));
    for subcommand in command
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
    {
        contexts(
            subcommand,
            format!("{path}/{}", subcommand.get_name()),
            result,
        );
    }
}

pub fn run(shell: Shell, command: Command) -> Result<()> {
    write(shell, command, &mut io::stdout().lock())
}

pub fn write(shell: Shell, mut command: Command, out: &mut impl Write) -> Result<()> {
    command.build();
    let mut table = Vec::new();
    contexts(&command, String::new(), &mut table);
    match shell {
        Shell::Bash | Shell::Zsh => {
            out.write_all(
                br#"_git_peer_words() {
    local peer_context='' arg
    for arg in "$@"; do
        case "$peer_context/$arg" in
"#,
            )?;
            for (path, _) in table.iter().skip(1) {
                writeln!(out, "            '{path}') peer_context='{path}' ;;")?;
            }
            out.write_all(
                br#"        esac
    done
    case "$peer_context" in
"#,
            )?;
            for (path, values) in &table {
                writeln!(
                    out,
                    "        '{path}') printf '%s\\n' '{}' ;;",
                    values.join(" ")
                )?;
            }
            out.write_all(b"    esac\n}\n")?;
            match shell {
                Shell::Bash => out.write_all(
                    br#"_git_peer() {
    local i start=1
    for ((i=1; i<cword; i++)); do
        if [[ ${words[i]} == peer ]]; then
            start=$((i + 1))
            break
        fi
    done
    __gitcomp "$(_git_peer_words "${words[@]:start:cword-start}")"
}
_git_peer_standalone() {
    local candidates
    candidates=$(_git_peer_words "${COMP_WORDS[@]:1:COMP_CWORD-1}")
    COMPREPLY=($(compgen -W "$candidates" -- "${COMP_WORDS[COMP_CWORD]}"))
}
complete -F _git_peer_standalone git-peer
"#,
                )?,
                Shell::Zsh => out.write_all(
                    br#"_git-peer() {
    local -a arguments candidates
    local matches
    if (( CURRENT > 2 )); then
        arguments=("${(@)words[2,CURRENT-1]}")
    fi
    matches=$(_git_peer_words "${arguments[@]}")
    candidates=(${=matches})
    compadd -- "${candidates[@]}"
}
compdef _git-peer git-peer
"#,
                )?,
                Shell::Fish => unreachable!(),
            }
        }
        Shell::Fish => {
            out.write_all(
                br#"function __git_peer_context
    set -l words (commandline -opc)
    if test "$words[1]" = git
        set -l peer (contains -i -- peer $words)
        test -n "$peer"; or return 1
        set -l after_peer (math $peer + 1)
        set words $words[$after_peer..-1]
    else
        set -e words[1]
    end
    set -l peer_context ''
    for arg in $words
        switch "$peer_context/$arg"
"#,
            )?;
            for (path, _) in table.iter().skip(1) {
                writeln!(
                    out,
                    "            case '{path}'\n                set peer_context '{path}'"
                )?;
            }
            out.write_all(
                b"        end\n    end\n    test \"$peer_context\" = \"$argv[1]\"\nend\n",
            )?;
            for (path, values) in &table {
                for cmd in ["git", "git-peer"] {
                    for value in values {
                        let condition = format!("-n \"__git_peer_context '{path}'\"");
                        if let Some(option) = value.strip_prefix("--") {
                            writeln!(out, "complete -c {cmd} -f {condition} -l '{option}'")?;
                        } else {
                            writeln!(out, "complete -c {cmd} -f {condition} -a '{value}'")?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
