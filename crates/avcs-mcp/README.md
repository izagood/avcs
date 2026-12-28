# avcs-mcp

The MCP server that `avcs mcp` runs. Tools, resources and prompts are those of the TypeScript
[`src/mcp/server.ts`](https://github.com/izagood/avcs/blob/5bb716d90e62aea5aa381d99956a40252ac8940a/src/mcp/server.ts);
`test/cross/mcp.test.ts` compares the answers of the two.

`src/surface.json` holds the names, descriptions and input schemas. Only the tools that this version
has are advertised.
