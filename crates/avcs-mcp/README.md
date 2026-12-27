# avcs-mcp

The MCP server that `avcs mcp` runs. Tools, resources and prompts are those of `src/mcp/server.ts`;
`test/cross/mcp.test.ts` compares the answers of the two.

`src/surface.json` holds the names, descriptions and input schemas. Only the tools that this version
has are advertised.
