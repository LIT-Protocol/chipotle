export function validateAuditReport(audit, status) {
  const vulnerabilities = audit?.vulnerabilities;
  if (
    ![0, 1].includes(status) ||
    audit?.error ||
    !Array.isArray(vulnerabilities?.list) ||
    !Number.isInteger(vulnerabilities.count) ||
    vulnerabilities.count !== vulnerabilities.list.length ||
    vulnerabilities.found !== vulnerabilities.count > 0 ||
    !audit.warnings ||
    typeof audit.warnings !== "object" ||
    Array.isArray(audit.warnings) ||
    !Object.values(audit.warnings).every(Array.isArray)
  )
    throw new Error("Invalid or failed cargo audit report");
  const issues = [
    ...vulnerabilities.list,
    ...Object.values(audit.warnings).flat(),
  ];
  if (status !== 0 && issues.length === 0)
    throw new Error("cargo audit failed without findings");
  for (const issue of issues) {
    if (
      ![
        issue?.advisory?.id,
        issue?.advisory?.title,
        issue?.package?.name,
        issue?.package?.version,
      ].every((value) => typeof value === "string" && value.length > 0)
    )
      throw new Error("Malformed cargo audit finding");
  }
  return issues;
}
