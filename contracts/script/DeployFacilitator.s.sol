// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Script, console} from "forge-std/Script.sol";
import {Facilitator} from "../src/Facilitator.sol";

/// Facilitator deployment, once per chain. Trusted signers are added afterwards by its owner.
/// See "Setting it up" in docs/retail-flow.md.
contract DeployFacilitator is Script {
    function run() external {
        // The account that manages the trusted signer list. Defaults to the deployer:
        // `FACILITATOR_OWNER=0x... make deploy-facilitator ...`.
        address facilitatorOwner = vm.envOr("FACILITATOR_OWNER", msg.sender);

        vm.startBroadcast();
        Facilitator facilitator = new Facilitator(facilitatorOwner);
        vm.stopBroadcast();
        console.log("Facilitator deployed at:", address(facilitator));
        console.log("facilitator owner:", facilitatorOwner);
    }
}
