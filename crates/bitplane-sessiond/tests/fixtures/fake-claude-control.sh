#!/bin/sh
# A claude that speaks the control protocol as `$FAKE/script` tells it to. The
# script is sourced, with these functions; what it doesn't expect itself is
# answered as a healthy claude would, also after its end.
if [ "$1" = --version ]; then
  printf '%s (Claude Code)\n' "$(cat "$FAKE/version" 2>/dev/null || echo 2.1.358)"
  exit 0
fi
printf '%s\n' "$@" > "$FAKE/argv"
env > "$FAKE/env"
pwd -P > "$FAKE/cwd"

emit() { printf '%s\n' "$1"; }
# Answers the control request read last.
respond() {
  emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$id\",\"response\":$1}}"
}
refuse() {
  emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"error\",\"request_id\":\"$id\",\"error\":\"$1\"}}"
}
state() { emit "{\"type\":\"system\",\"subtype\":\"session_state_changed\",\"state\":\"$1\"}"; }
lifecycle() { emit "{\"type\":\"command_lifecycle\",\"command_uuid\":\"$uuid\",\"state\":\"$1\"}"; }
# Takes up the user's message read last.
take_up() { state running; lifecycle started; }
ask() {
  emit "{\"type\":\"control_request\",\"request_id\":\"$1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"$2\",\"input\":$3,\"tool_use_id\":\"t1\"}}"
}
# Reads on until a line holds $1.
expect() {
  while IFS= read -r line; do
    printf '%s\n' "$line" >> "$FAKE/stdin"
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in *'"type":"user"'*) uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p') ;; esac
    case "$line" in
      *"$1"*) return ;;
      *'"subtype":"initialize"'*)
        respond '{"claude_code_version":"2.1.358","current_permission_mode":"default","account":{"email":"someone@example.com"},"models":[{"value":"default","supportedEffortLevels":["low","high"]},{"value":"haiku"}],"commands":[{"name":"compact"}]}' ;;
      *'"subtype":"get_context_usage"'*) respond '{"totalTokens":1200,"maxTokens":400000}' ;;
      *'"type":"control_request"'*) respond '{}' ;;
    esac
  done
  exit 0
}

. "$FAKE/script"
expect "nothing more"
