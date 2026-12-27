A fine-grained GitHub token with only the "Copilot Requests" permission now works as an ouro-v2 agent's Copilot sign-in, first or second, pasted in as it is. Before, no model answered with it: `ouro-v2 models --test --second` said "HTTP 404: Not Found".

When GitHub fails to exchange a Copilot sign-in for a session, the error now says that the token exchange failed, so it no longer reads as if the model were missing.
