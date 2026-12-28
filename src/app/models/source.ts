import { SourceType } from "./sourceType";

export class Source {
  id?: number;
  name?: string;
  url?: string;
  username?: string;
  password?: string;
  source_type?: SourceType;
  enabled?: boolean;
  use_tvg_id?: boolean;
  user_agent?: string;
  /// Set by the user; without it the provider's number counts, else 1.
  max_streams?: number;
  /// Connections the provider says the account has.
  provider_streams?: number;
  stream_user_agent?: string;
  last_updated?: number;
}
