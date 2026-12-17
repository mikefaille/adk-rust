- **Public `RealtimeError::kind()`** (`adk-realtime`): `RealtimeError::kind(&self) -> &'static str`
  is now `pub`, allowing downstream callers to emit the fixed snake_case variant name in
  structured logs and metrics without leaking error messages or provider payloads.
