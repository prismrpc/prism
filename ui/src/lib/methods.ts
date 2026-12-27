/** ALLOWED_METHODS in crates/prism-core/src/types.rs. A test compares them. */
export const METHODS = [
  "eth_blockNumber",
  "eth_getBlockByNumber",
  "eth_getBlockByHash",
  "eth_getLogs",
  "eth_getTransactionByHash",
  "eth_getTransactionReceipt",
  "eth_getBalance",
  "eth_getCode",
  "eth_getStorageAt",
  "eth_getTransactionCount",
  "eth_call",
  "eth_estimateGas",
  "eth_sendRawTransaction",
  "eth_gasPrice",
  "eth_maxPriorityFeePerGas",
  "eth_feeHistory",
  "eth_chainId",
  "net_version",
  "web3_clientVersion",
]

/** Includes methods of the key that this list does not know. Saving the form would remove them otherwise. */
export function methodChoices(selected: string[]) {
  return [...new Set([...METHODS, ...selected])]
}
