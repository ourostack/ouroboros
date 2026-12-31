import { runShepherdJudgeEvaluationCommand } from "./judge-evaluation-command"
import { emitNervesEvent } from "../../nerves/runtime"
import "../../heart/connect-time"
import { redactSecrets } from "./redact"

void runShepherdJudgeEvaluationCommand(process.argv.slice(2)).then(code => {
  // The JSON on stdout says why; stderr's last line names the failure for a script: 1 a run that finished and
  // failed, 2 a run that couldn't start or finish.
  const failure = code === 1 ? "not-passed" : "evaluation-error"
  if (code !== 0) process.stderr.write(`code: ${failure}\n`)
  process.exitCode = code
}).catch(error => {
  const detail = redactSecrets(String(error)).slice(0, 2000)
  emitNervesEvent({ component: "senses", level: "error", event: "senses.shepherd_judge_evaluation_entry_error",
    message: "classification command rejected unexpectedly", meta: { phase: "judge-classification-only", error: detail } })
  // eslint-disable-next-line no-console -- terminal UX: last-resort nonzero evaluation failure
  console.error(JSON.stringify({ error: detail, code: "evaluation-crashed", v1Qualified: false }))
  process.exitCode = 1
})
