- MCP `place_paper_order` no longer fails when you hold another position in the same currency. It and
  `preview_order` value other holdings at their current price, so losses on them count towards the
  daily-loss limit.
