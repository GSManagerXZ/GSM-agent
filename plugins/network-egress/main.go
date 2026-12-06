package main

import "os"

func main() {
	// 标准输出只承载协议；底层错误可能包含地址或凭据，不输出。
	if runWorker(os.Stdin, os.Stdout) != nil {
		os.Exit(1)
	}
}
