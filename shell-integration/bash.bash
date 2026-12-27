# Loaded after the user's .bashrc. Do not replace an existing DEBUG trap (for
# example bash-preexec), or install into shells with inherited DEBUG tracing.
[[ $- == *i* && $- != *T* && -z ${__vibeterm_loaded-} ]] || return
[[ -z $(trap -p DEBUG) ]] || return
__vibeterm_loaded=1
__vibeterm_ready=0
__vibeterm_running=0
__vibeterm_preexec() {
    local status=$?
    if [[ $__vibeterm_ready == 1 && $BASH_COMMAND != __vibeterm_precmd ]]; then
        __vibeterm_ready=0
        __vibeterm_running=1
        local entry number command_text='' HISTTIMEFORMAT=''
        entry=$(builtin history 1)
        entry=${entry#"${entry%%[! ]*}"}
        number=${entry%%[!0-9]*}
        if [[ -n $number && $number != "$__vibeterm_previous" ]]; then
            command_text=${entry:${#number}+2}
        fi
        if [[ $command_text == [[:space:]]* || $command_text == *[[:cntrl:]]* || ${#command_text} -gt 1024 ]]; then
            command_text=''
        fi
        printf '\e]2;__vibeterm_shell__;C;%s;END\a' "$command_text" >&2
    fi
    return "$status"
}
__vibeterm_precmd() {
    local status=$?
    __vibeterm_ready=0
    if [[ $__vibeterm_running == 1 ]]; then
        printf '\e]2;__vibeterm_shell__;S;%s\a\e]2;__vibeterm_shell__;D\a' "$status" >&2
    fi
    __vibeterm_running=0
    printf '\e]2;__vibeterm_shell__;A\a' >&2
    return "$status"
}
__vibeterm_prompt_ready() {
    local HISTTIMEFORMAT='' entry
    entry=$(builtin history 1)
    entry=${entry#"${entry%%[! ]*}"}
    __vibeterm_previous=${entry%%[!0-9]*}
    __vibeterm_ready=1
}
# Array assignment preserves both scalar and array PROMPT_COMMAND configurations.
PROMPT_COMMAND=(__vibeterm_precmd "${PROMPT_COMMAND[@]}" __vibeterm_prompt_ready)
trap '__vibeterm_preexec' DEBUG
