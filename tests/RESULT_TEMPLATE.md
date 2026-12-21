# Professional Test Report Template - minikv v3.0.0

Use this template to record results for each manual scenario execution.
Complete all sections to ensure traceability and reproducibility.

## General Information

- Date:
- Tester:
- Scenario ID and Name:
- Build/Version (`git rev-parse --short HEAD`):
- Environment (local, Docker):
- Cluster configuration (coordinator, volumes, replicas):

## Objective

- Objective:
- Scope:
- Preconditions:

## Steps Executed

1. 
2. 
3. 

## Commands Used

```bash
# Paste exact commands used during execution
```

## Verification Points

- 
- 
- 

## Observed Results

- 
- 
- 

## Metrics and Logs

- Metrics endpoint sample (`GET /metrics`):
- Health endpoints (`GET /health/live`, `GET /health/ready`):
- Coordinator logs:
- Volume logs:
- Additional evidence:

## Scenario Status

- [ ] Pass
- [ ] Fail
- Notes:

## Feature-Specific Checklist

### Reliability and Consistency

- [ ] Node failure recovery validated
- [ ] Split-brain resistance validated
- [ ] Consistency across replicas validated

### Operations and Security

- [ ] Writes with `X-Minikv-TTL` answer `501` and store nothing
- [ ] Volume restart: deleted keys stay deleted

## Attachments

- Screenshots:
- Log extracts:
- Metrics snapshots:
- Additional artifacts:

## Final Notes

- Risks identified:
- Follow-up actions:
- Owner:
- Target date:
